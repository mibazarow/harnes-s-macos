import Foundation
import GRDB

/// Walks a folder, chunks text files, and stores them as searchable memory
/// (FTS + embeddings when a backend is available).
actor WorkspaceIndexer {
    struct Progress: Sendable {
        var filesSeen = 0
        var filesIndexed = 0
        var chunksIndexed = 0
        var skipped = 0
        /// Files whose content changed since the last run (indexed, not skipped).
        var filesChanged = 0
        /// Sources present in the database but missing on disk.
        var filesDeleted = 0
        /// Vectors computed by the embedding model during this run.
        var vectorsComputed = 0
        var current = ""
        var finished = false
        var error: String?
        var complete = true
        var limitHit = false
        var ignored = 0
        var generation = UUID().uuidString
    }

    struct Coverage: Codable, Sendable, Equatable {
        struct Report: Codable, Sendable, Equatable {
            var generation: String
            var root: String
            var scannedAt: String
            var complete: Bool
            var limitHit: Bool
            var filesSeen: Int
            var filesIndexed: Int
            var chunksIndexed: Int
            var filesDeleted: Int
            var ignored: Int
            var error: String?
        }
        static func key(root: String) -> String {
            "workspace.index." + MemoryService.hash(root)
        }
    }

    private let database: AppDatabase
    private let embeddings: EmbeddingsService?
    private let memory: MemoryService

    private let textExtensions: Set<String> = [
        "swift", "m", "mm", "h", "c", "cpp", "hpp", "js", "jsx", "ts", "tsx",
        "py", "rb", "go", "rs", "php", "java", "kt", "sql", "sh", "zsh",
        "md", "txt", "json", "yml", "yaml", "toml", "ini", "cfg", "css", "scss",
        "html", "xml", "vue", "svelte"
    ]

    private let skipDirectories: Set<String> = [
        ".git", "node_modules", ".build", "build", "dist", "vendor",
        ".venv", "venv", "Pods", "DerivedData", ".next", "target", "__pycache__"
    ]

    private let maxFileSize = 512 * 1024
    private let chunkSize = 1_200
    /// Overlap keeps a function or a sentence from being cut in half at the seam.
    private let chunkOverlap = 200
    /// R71: the coverage report must say "incomplete", not "ready", when this is hit.
    private let maxFiles: Int

    init(database: AppDatabase, memory: MemoryService, embeddings: EmbeddingsService?,
         maxFiles: Int = 3_000) {
        self.database = database
        self.memory = memory
        self.embeddings = embeddings
        self.maxFiles = maxFiles
    }

    func index(root: URL) async -> Progress {
        var progress = Progress()

        let collection = collectFiles(root: root)
        let files = collection.files
        progress.filesSeen = files.count
        progress.limitHit = collection.limitHit
        progress.ignored = collection.ignored
        let existing = existingSources(root: root)
        var seen = Set<String>()

        let hasEmbeddings: Bool
        if let embeddings {
            if embeddings.hasLocalModel {
                hasEmbeddings = true
            } else {
                hasEmbeddings = (try? await embeddings.embed(["probe"])) != nil
            }
        } else {
            hasEmbeddings = false
        }

        guard hasEmbeddings, let embeddings else {
            progress.error = "эмбеддинги недоступны — индексирую только текст"
            await indexWithoutVectors(
                files: files, root: root, existing: existing, progress: &progress
            )
            progress.finished = true
            return progress
        }

        for file in files {
            if Task.isCancelled { break }
            progress.current = file.path

            do {
                let text = try String(contentsOf: file, encoding: .utf8)
                let fileHash = MemoryService.hash(text)
                let unchanged = (try? isUnchanged(path: file.path, hash: fileHash)) == true

                seen.insert(file.path)
                let pieces = Self.chunkRanges(text, size: chunkSize, overlap: chunkOverlap)
                if pieces.isEmpty {
                    // R71: an emptied file must not keep its old chunks.
                    _ = try await memory.syncChunks(
                        source: file.path, chunks: [], tags: [], workspaceRoot: root.path
                    )
                    try record(path: file.path, hash: fileHash)
                    progress.skipped += 1
                    continue
                }
                let chunks = pieces.map(\.text)
                let hashes = chunks.map(MemoryService.hash)

                // One query for the whole file: which chunks already have a vector.
                // Only genuinely new text goes through the model, in one batch.
                var vectors = (try? await embeddings.vectors(
                    refKind: "memory",
                    textHashes: hashes
                )) ?? [:]

                let missing = chunks.indices.filter { vectors[hashes[$0]] == nil }
                if !missing.isEmpty {
                    progress.vectorsComputed += missing.count
                    let computed = try await embeddings.embed(missing.map { chunks[$0] })
                    for (offset, index) in missing.enumerated() where offset < computed.count {
                        vectors[hashes[index]] = computed[offset]
                    }
                }

                // One transaction for the file: unchanged chunks keep their rows and
                // vectors, vanished chunks are removed so search stops returning old code.
                let ids = try await memory.syncChunks(
                    source: file.path,
                    chunks: zip(pieces, hashes).map {
                        MemoryService.IndexedChunk(
                            text: $0.0.text, hash: $0.1,
                            lineStart: $0.0.startLine, lineEnd: $0.0.endLine,
                            ordinal: $0.0.ordinal
                        )
                    },
                    tags: [file.lastPathComponent],
                    workspaceRoot: root.path
                )

                var stores: [(refID: String, vector: EmbeddingsService.Vector, textHash: String)] = []
                stores.reserveCapacity(ids.count)
                for (index, id) in ids.enumerated() {
                    guard index < hashes.count, let vector = vectors[hashes[index]] else { continue }
                    stores.append((String(id), vector, hashes[index]))
                }
                try? await embeddings.storeBatch(refKind: "memory", items: stores)

                progress.chunksIndexed += ids.count

                try record(path: file.path, hash: fileHash)
                progress.filesIndexed += 1
                if unchanged { progress.skipped += 1 } else { progress.filesChanged += 1 }
            } catch {
                progress.skipped += 1
            }
        }

        let cancelled = Task.isCancelled
        let complete = !cancelled && progress.error == nil && !collection.limitHit
        if complete {
            let stale = existing.subtracting(seen)
            progress.filesDeleted = stale.count
            _ = try? await memory.removeSources(stale)
        }
        progress.complete = complete
        if collection.limitHit {
            progress.error = "лимит \(maxFiles) файлов: покрытие неполное"
        }
        await saveCoverage(progress, root: root)
        progress.finished = true
        progress.current = ""
        return progress
    }

    /// Sources stored for this root: everything a later run could find deleted.
    ///
    /// Enumeration returns resolved paths (`/private/var/...` on macOS) while the caller
    /// may hand us `/var/...`; both spellings are compared so the prefix match works.
    private func existingSources(root: URL) -> Set<String> {
        let all = (try? database.queue.read { db in
            try String.fetchAll(
                db,
                sql: "SELECT DISTINCT source FROM memory WHERE scope = 'workspace' AND source IS NOT NULL"
            )
        }) ?? []
        let roots = Self.pathVariants(root.path)
        return Set(all.filter { source in
            Self.pathVariants(source).contains { candidate in
                roots.contains { candidate == $0 || candidate.hasPrefix($0 + "/") }
            }
        })
    }

    private static func pathVariants(_ path: String) -> Set<String> {
        var variants: Set<String> = [path, URL(fileURLWithPath: path).standardizedFileURL.path]
        if path.hasPrefix("/private/") {
            variants.insert(String(path.dropFirst("/private".count)))
        } else if path.hasPrefix("/") {
            variants.insert("/private" + path)
        }
        return variants
    }

    private func isUnchanged(path: String, hash: String) throws -> Bool {
        try database.queue.read { db in
            try String.fetchOne(
                db,
                sql: "SELECT hash FROM indexed_files WHERE path = ?",
                arguments: [path]
            ) == hash
        }
    }

    private func record(path: String, hash: String) throws {
        try database.queue.write { db in
            try db.execute(sql: """
                INSERT INTO indexed_files (path, hash, updated_at) VALUES (?, ?, ?)
                ON CONFLICT(path) DO UPDATE SET hash = excluded.hash, updated_at = excluded.updated_at
                """, arguments: [path, hash, Timestamps.now()])
        }
    }

    private func indexWithoutVectors(
        files: [URL],
        root: URL,
        existing: Set<String>,
        progress: inout Progress
    ) async {
        var seen = Set<String>()
        for file in files {
            if Task.isCancelled { break }
            progress.current = file.path
            guard let text = try? String(contentsOf: file, encoding: .utf8) else {
                progress.skipped += 1
                continue
            }

            seen.insert(file.path)
            let fileHash = MemoryService.hash(text)
            let unchanged = (try? isUnchanged(path: file.path, hash: fileHash)) == true
            let pieces = Self.chunkRanges(text, size: chunkSize, overlap: chunkOverlap)
            let hashes = pieces.map { MemoryService.hash($0.text) }
            if let ids = try? await memory.syncChunks(
                source: file.path,
                chunks: zip(pieces, hashes).map {
                    MemoryService.IndexedChunk(
                        text: $0.0.text, hash: $0.1,
                        lineStart: $0.0.startLine, lineEnd: $0.0.endLine,
                        ordinal: $0.0.ordinal
                    )
                },
                tags: [file.lastPathComponent],
                workspaceRoot: root.path
            ) {
                progress.chunksIndexed += ids.count
            }
            try? record(path: file.path, hash: fileHash)
            progress.filesIndexed += 1
            if unchanged { progress.skipped += 1 } else { progress.filesChanged += 1 }
        }
        let complete = !Task.isCancelled && !progress.limitHit
        if complete {
            let stale = existing.subtracting(seen)
            progress.filesDeleted = stale.count
            _ = try? await memory.removeSources(stale)
        }
        progress.complete = complete
        if progress.limitHit {
            progress.error = "лимит \(maxFiles) файлов: покрытие неполное"
        }
        await saveCoverage(progress, root: root)
        progress.current = ""
    }

    private struct Collection {
        var files: [URL]
        var limitHit: Bool
        var ignored: Int
    }

    private struct IgnoreRule {
        var pattern: String
        var directoryOnly: Bool
        var anchored: Bool

        func matches(relative path: String) -> Bool {
            var pattern = pattern
            if directoryOnly {
                let components = path.split(separator: "/")
                if pattern.hasPrefix("*.") {
                    let suffix = String(pattern.dropFirst())
                    return components.contains { $0.hasSuffix(suffix) }
                }
                return components.contains { $0 == pattern }
            }
            if anchored {
                if pattern.hasPrefix("*.") {
                    return path.hasSuffix(String(pattern.dropFirst()))
                }
                return path == pattern || path.hasPrefix(pattern + "/")
            }
            if pattern.hasPrefix("*.") {
                return path.split(separator: "/").last?.hasSuffix(String(pattern.dropFirst())) == true
            }
            if pattern.contains("*") {
                let parts = pattern.split(separator: "*", omittingEmptySubsequences: false)
                if let first = parts.first, let last = parts.last {
                    return path.hasPrefix(String(first)) && path.hasSuffix(String(last))
                }
            }
            return path.split(separator: "/").contains { $0 == pattern }
                || path.hasPrefix(pattern + "/")
        }
    }

    private func ignoreRules(root: URL) -> [IgnoreRule] {
        let file = root.appendingPathComponent(".gitignore")
        guard let text = try? String(contentsOf: file, encoding: .utf8) else { return [] }
        return text.split(separator: "\n").compactMap { raw -> IgnoreRule? in
            var line = raw.trimmingCharacters(in: .whitespaces)
            guard !line.isEmpty, !line.hasPrefix("#"), !line.hasPrefix("!") else { return nil }
            let directoryOnly = line.hasSuffix("/")
            if directoryOnly { line.removeLast() }
            let anchored = line.hasPrefix("/")
            if anchored { line.removeFirst() }
            guard !line.isEmpty else { return nil }
            return IgnoreRule(pattern: line, directoryOnly: directoryOnly, anchored: anchored)
        }
    }

    /// R71: secrets are excluded before reading, not after indexing.
    static func isSecretConfig(_ name: String) -> Bool {
        let lower = name.lowercased()
        if lower == ".env" || lower.hasPrefix(".env.") || lower.hasSuffix(".env") { return true }
        let needles = ["secret", "credential", "password", "passwd", "id_rsa",
                       "id_ed25519", ".pem", ".p12", ".pfx", "token"]
        return needles.contains { lower.contains($0) }
    }

    private func collectFiles(root: URL) -> Collection {
        var results: [URL] = []
        let keys: [URLResourceKey] = [.isDirectoryKey, .isRegularFileKey, .fileSizeKey]
        let rules = ignoreRules(root: root)
        var ignored = 0
        var limitHit = false

        guard let enumerator = FileManager.default.enumerator(
            at: root,
            includingPropertiesForKeys: keys,
            options: [.skipsHiddenFiles, .skipsPackageDescendants]
        ) else {
            return Collection(files: [], limitHit: false, ignored: 0)
        }

        for case let url as URL in enumerator {
            guard let values = try? url.resourceValues(forKeys: Set(keys)) else { continue }
            let relative = url.path.replacingOccurrences(of: root.path + "/", with: "")

            if rules.contains(where: { $0.matches(relative: relative) }) {
                ignored += 1
                if values.isDirectory == true { enumerator.skipDescendants() }
                continue
            }

            if values.isDirectory == true {
                if skipDirectories.contains(url.lastPathComponent) {
                    enumerator.skipDescendants()
                }
                continue
            }

            guard values.isRegularFile == true else { continue }
            guard textExtensions.contains(url.pathExtension.lowercased()) else { continue }
            guard (values.fileSize ?? 0) <= maxFileSize else { continue }
            guard !Self.isSecretConfig(url.lastPathComponent) else {
                ignored += 1
                continue
            }
            results.append(url)

            if results.count >= maxFiles {
                limitHit = true
                break
            }
        }

        return Collection(files: results, limitHit: limitHit, ignored: ignored)
    }

    private func saveCoverage(_ progress: Progress, root: URL) async {
        let report = Coverage.Report(
            generation: progress.generation, root: root.path,
            scannedAt: Timestamps.now(), complete: progress.complete,
            limitHit: progress.limitHit, filesSeen: progress.filesSeen,
            filesIndexed: progress.filesIndexed, chunksIndexed: progress.chunksIndexed,
            filesDeleted: progress.filesDeleted, ignored: progress.ignored,
            error: progress.error
        )
        guard let data = try? JSONEncoder().encode(report),
              let raw = String(data: data, encoding: .utf8) else { return }
        try? await database.queue.write { db in
            try AppStateStore.write(db, key: Coverage.key(root: root.path), value: raw)
        }
    }

    func coverage(root: URL) async throws -> Coverage.Report? {
        try await database.queue.read { db in
            guard let raw = try AppStateStore.read(db, key: Coverage.key(root: root.path)),
                  let data = raw.data(using: .utf8) else { return nil }
            return try? JSONDecoder().decode(Coverage.Report.self, from: data)
        }
    }

    struct Piece: Sendable, Equatable {
        let text: String
        let startLine: Int
        let endLine: Int
        let ordinal: Int
    }

    /// R71: the same split as `chunk`, with the line range of each piece.
    static func chunkRanges(_ text: String, size: Int,
                            overlap: Int = 0) -> [Piece] {
        let source = text
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed.count > 20 else { return [] }
        let leading = source.distance(from: source.startIndex,
                                      to: source.firstIndex(of: trimmed.first!) ?? source.startIndex)
        var pieces: [Piece] = []
        var cursor = 0
        var ordinal = 0
        func line(_ offset: Int) -> Int {
            let prefix = source.prefix(offset + leading)
            return 1 + prefix.filter { $0 == "\n" }.count
        }
        for piece in chunk(trimmed, size: size, overlap: overlap) {
            let start = line(cursor)
            let end = line(cursor + piece.count)
            pieces.append(Piece(text: piece, startLine: start, endLine: end,
                                ordinal: ordinal))
            cursor += max(1, piece.count - min(overlap, size / 2))
            ordinal += 1
        }
        return pieces
    }

    static func chunk(_ text: String, size: Int, overlap: Int = 0) -> [String] {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed.count > 20 else { return [] }
        guard trimmed.count > size else { return [trimmed] }

        var chunks: [String] = []
        var start = trimmed.startIndex

        while start < trimmed.endIndex {
            var end = trimmed.index(start, offsetBy: size, limitedBy: trimmed.endIndex) ?? trimmed.endIndex

            // Prefer a paragraph or line break, then a space, in the last fifth of the
            // window, so a chunk rarely ends mid-word or mid-statement.
            if end < trimmed.endIndex {
                let window = trimmed.index(start, offsetBy: size * 4 / 5, limitedBy: end) ?? start
                if let line = trimmed[window..<end].lastIndex(where: { $0 == "\n" }) {
                    end = trimmed.index(after: line)
                } else if let space = trimmed[window..<end].lastIndex(where: { $0 == " " }) {
                    end = space
                }
            }

            let piece = trimmed[start..<end].trimmingCharacters(in: .whitespacesAndNewlines)
            if piece.count > 20 { chunks.append(piece) }
            guard end < trimmed.endIndex else { break }

            let next = trimmed.index(end, offsetBy: -min(overlap, size / 2), limitedBy: trimmed.startIndex) ?? end
            // Always advance, otherwise an odd boundary loops forever.
            start = next > start ? next : end
        }

        return chunks
    }
}
