import CryptoKit
import Foundation
import GRDB

/// R73: a stable source ID for an attachment or a large tool result. The model reads a
/// range by id instead of asking to paste the file again, and another scope cannot read it.
struct ArtifactMeta: Sendable, Equatable {
    let id: String
    let sha256: String
    let name: String
    let mime: String
    let bytes: Int
    let scope: String
    let workspaceRoot: String?
    let createdAt: String
}

actor ArtifactStore {
    private let database: AppDatabase
    private let root: URL
    private let chunkSize = 4_000

    init(database: AppDatabase, root: URL = AppPaths.artifactsDirectory) {
        self.database = database
        self.root = root
    }

    static func hash(_ data: Data) -> String {
        SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
    }

    @discardableResult
    func ingest(
        data: Data, name: String, mime: String, scope: String,
        workspaceRoot: String? = nil, source: String, now: Date = Date()
    ) throws -> ArtifactMeta {
        let digest = Self.hash(data)
        if let existing = try find(sha256: digest, scope: scope, workspaceRoot: workspaceRoot) {
            return existing
        }
        let id = UUID().uuidString
        try AppPaths.ensureDirectory(root)
        let ext = (name as NSString).pathExtension
        let file = root.appendingPathComponent(digest + (ext.isEmpty ? "" : "." + ext))
        if !FileManager.default.fileExists(atPath: file.path) {
            try data.write(to: file, options: [.atomic])
            try FileManager.default.setAttributes([.posixPermissions: 0o600],
                                                  ofItemAtPath: file.path)
        }
        let text = String(data: data, encoding: .utf8)
        try database.queue.write { db in
            try db.execute(sql: """
                INSERT INTO artifacts (id, sha256, name, mime, bytes, scope, workspace_root,
                    source, stored_path, created_at)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """, arguments: [
                    id, digest, name, mime, data.count, scope, workspaceRoot, source,
                    file.path, now.ISO8601Format()
                ])
            if let text {
                for chunk in Self.chunks(text, size: chunkSize) {
                    try db.execute(sql: """
                        INSERT INTO artifact_chunks (artifact_id, ordinal, page, start_offset,
                            end_offset, text)
                        VALUES (?, ?, NULL, ?, ?, ?)
                        """, arguments: [id, chunk.ordinal, chunk.start, chunk.end, chunk.text])
                }
            }
        }
        return ArtifactMeta(
            id: id, sha256: digest, name: name, mime: mime, bytes: data.count,
            scope: scope, workspaceRoot: workspaceRoot, createdAt: now.ISO8601Format()
        )
    }

    func meta(id: String) throws -> ArtifactMeta? {
        try database.queue.read { db in
            try Row.fetchOne(db, sql: """
                SELECT * FROM artifacts WHERE id = ? AND deleted_at IS NULL
                """, arguments: [id])
                .map(Self.decode)
        }
    }

    /// Scoped read. `offset` is a byte offset; text results are returned as UTF-8.
    func read(id: String, offset: Int = 0, limit: Int = 8_000,
              scope: String, workspaceRoot: String?) throws -> (meta: ArtifactMeta, text: String, truncated: Bool) {
        guard let meta = try meta(id: id), meta.scope == scope,
              (meta.workspaceRoot ?? "") == (workspaceRoot ?? "") else {
            throw ConfigurationError.notFound("artifact \(id) в этой области")
        }
        guard let all = try? Data(contentsOf: URL(fileURLWithPath: storedPath(id: id))) else {
            throw ConfigurationError.notFound("файл artifact \(id)")
        }
        let start = min(max(offset, 0), all.count)
        let end = min(all.count, start + max(limit, 1))
        let slice = all.subdata(in: start..<end)
        return (meta, String(decoding: slice, as: UTF8.self), end < all.count)
    }

    func delete(id: String, scope: String, workspaceRoot: String?) throws {
        guard let meta = try meta(id: id), meta.scope == scope,
              (meta.workspaceRoot ?? "") == (workspaceRoot ?? "") else {
            throw ConfigurationError.notFound("artifact \(id)")
        }
        try database.queue.write { db in
            try db.execute(sql: "UPDATE artifacts SET deleted_at = ? WHERE id = ?",
                           arguments: [Timestamps.now(), id])
            // Derived text must not keep answering after the source is gone.
            try db.execute(sql: "DELETE FROM artifact_chunks WHERE artifact_id = ?",
                           arguments: [id])
        }
    }

    func chunks(id: String, limit: Int = 20) throws -> [(ordinal: Int, text: String)] {
        try database.queue.read { db in
            try Row.fetchAll(db, sql: """
                SELECT ordinal, text FROM artifact_chunks WHERE artifact_id = ?
                ORDER BY ordinal LIMIT \(limit)
                """, arguments: [id]).map { ($0["ordinal"], $0["text"]) }
        }
    }

    private func storedPath(id: String) throws -> String {
        guard let path = try database.queue.read({ db in
            try String.fetchOne(db, sql: "SELECT stored_path FROM artifacts WHERE id = ?",
                                arguments: [id])
        }) else {
            throw ConfigurationError.notFound("artifact \(id)")
        }
        return path
    }

    private func find(sha256: String, scope: String, workspaceRoot: String?) throws -> ArtifactMeta? {
        try database.queue.read { db in
            try Row.fetchOne(db, sql: """
                SELECT * FROM artifacts WHERE sha256 = ? AND scope = ?
                  AND (workspace_root IS ?) AND deleted_at IS NULL LIMIT 1
                """, arguments: [sha256, scope, workspaceRoot]).map(Self.decode)
        }
    }

    private static func decode(_ row: Row) -> ArtifactMeta {
        ArtifactMeta(
            id: row["id"], sha256: row["sha256"], name: row["name"], mime: row["mime"],
            bytes: row["bytes"], scope: row["scope"], workspaceRoot: row["workspace_root"],
            createdAt: row["created_at"]
        )
    }

    private struct TextChunk {
        let ordinal: Int
        let start: Int
        let end: Int
        let text: String
    }

    private static func chunks(_ text: String, size: Int) -> [TextChunk] {
        var result: [TextChunk] = []
        var start = 0
        var ordinal = 0
        while start < text.count {
            let end = min(text.count, start + size)
            let lower = text.index(text.startIndex, offsetBy: start)
            let upper = text.index(text.startIndex, offsetBy: end)
            let piece = String(text[lower..<upper])
            result.append(TextChunk(ordinal: ordinal, start: start, end: end, text: piece))
            start = end
            ordinal += 1
        }
        return result
    }
}

