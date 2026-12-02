import CryptoKit
import Foundation
import GRDB

/// R48: the small vocabulary the graph actually uses. `about` links a fact to a person,
/// `supersedes` points from the replacement to the record it replaced, `contradicts`
/// marks two current records that cannot both be true, `refines` narrows an earlier
/// record, and `related` is the undirected fallback.
enum MemoryRelation: String, CaseIterable, Sendable {
    case about
    case supersedes
    case contradicts
    case refines
    case related

    /// Relations a retrieval walk must not follow: `supersedes` leads to the outdated
    /// record, which the active clause already hides.
    static let notTraversed: Set<String> = [MemoryRelation.supersedes.rawValue]
}

actor MemoryService {
    private let database: AppDatabase
    private let backupDirectory: URL

    /// R48: one hop is worth this share of the match that found the seed. Deeper walks
    /// turn a 328-record base into noise.
    static let linkWeight: Double = 0.6

    /// High similarity only nominates candidates; it never authorizes consolidation.
    /// Measured on the live base (182 embedded records): unrelated pairs sit near 0.70,
    /// so 0.93 is the top ~1% and 0.86 is the middle band that needs lexical support.
    static let reportExact = 0.93
    static let reportLikely = 0.86
    /// Token Jaccard on long facts is tiny (median 0.03), so the old 0.88 never fired.
    static let reportLikelyJaccard = 0.4

    static func saveReport(_ report: String, directory: URL, date: Date = .now) throws -> URL {
        try AppPaths.ensureDirectory(directory)
        let url = directory.appendingPathComponent("memory-report-\(String(date.ISO8601Format().prefix(10))).md")
        let temporary = directory.appendingPathComponent(".memory-report-\(UUID().uuidString)")
        guard FileManager.default.createFile(atPath: temporary.path, contents: Data(report.utf8),
                                            attributes: [.posixPermissions: 0o600]) else {
            throw ConfigurationError.invalidArguments("Не удалось сохранить отчёт памяти.")
        }
        defer { try? FileManager.default.removeItem(at: temporary) }
        if FileManager.default.fileExists(atPath: url.path) {
            _ = try FileManager.default.replaceItemAt(url, withItemAt: temporary,
                                                      options: .usingNewMetadataOnly)
        } else {
            try FileManager.default.moveItem(at: temporary, to: url)
        }
        return url
    }

    func maintenanceReport() throws -> String {
        try database.queue.read { db in
            let items = try Row.fetchAll(db, sql: "SELECT * FROM memory WHERE scope = 'user' AND \(Self.activeClause) ORDER BY id")
                .map(Self.item(from:))
            let rows = try Row.fetchAll(db, sql: "SELECT ref_id, model, vector FROM embeddings WHERE ref_kind = 'memory' ORDER BY updated_at, model")
            var vectors: [Int64: (String, [Float])] = [:]
            for row in rows {
                let ref: String = row["ref_id"]
                let blob: Data = row["vector"]
                if let id = Int64(ref), let vector = EmbeddingsService.decode(blob) {
                    vectors[id] = (row["model"], vector)
                }
            }
            var exact: [[MemoryItem]] = []
            var likely: [[MemoryItem]] = []
            var conflicts: [String] = []
            for (index, item) in items.enumerated() {
                for other in items.dropFirst(index + 1) where other.area == item.area {
                    if MemoryContradiction.conflicts(item, other) {
                        let newer = item.createdAt > other.createdAt ? item : other
                        conflicts.append("#\(item.id) / #\(other.id): новее #\(newer.id) (\(newer.createdAt))\n\(item.content)\n\(other.content)")
                        continue
                    }
                    let jaccard = Self.jaccard(Self.tokenSet(item.content), Self.tokenSet(other.content))
                    let cosine: Double? = {
                        guard let a = vectors[item.id], let b = vectors[other.id], a.0 == b.0 else { return nil }
                        return EmbeddingsService.cosine(a.1, b.1)
                    }()
                    if let cosine, cosine >= Self.reportExact, jaccard >= Self.reportLikelyJaccard {
                        Self.appendPair([item, other], to: &exact)
                    } else if let cosine, cosine >= Self.reportLikely, jaccard >= Self.reportLikelyJaccard {
                        Self.appendPair([item, other], to: &likely)
                    }
                }
            }
            let unread = items.filter { $0.hits == 0 && !$0.pinned }
            // R49: a record may be unread because it is ballast, because it is outdated,
            // or because the index lost it. The third case is a code bug, not a content
            // problem, so the report names the ids whose own words do not answer from
            // `memory_fts`. A plain rowid lookup is not enough: an external-content FTS
            // table can still find the row through the content table.
            let missingFromIndex = unread.compactMap { item -> Int64? in
                let tokens = Self.tokenSet(item.content).sorted().prefix(5)
                guard !tokens.isEmpty else { return nil }
                let match = tokens.map { "\"\($0)\"*" }.joined(separator: " OR ")
                let indexed = try? Int64.fetchOne(
                    db,
                    sql: "SELECT rowid FROM memory_fts WHERE memory_fts MATCH ? AND rowid = ?",
                    arguments: [match, item.id]
                )
                return indexed == nil ? item.id : nil
            }
            var sections = ["# Отчёт памяти",
                            "Точных дублей: \(exact.count); похожих на проверку: \(likely.count); непрочитанных незакреплённых: \(unread.count).",
                            "Только предложения. Данные памяти не изменены. Сводки требуют проверки смысла и подтверждения."]
            sections.append(Self.reportSection("Точные дубли", groups: exact))
            sections.append(Self.reportSection("Похожие, проверь", groups: likely))
            sections.append("## Противоречия\n" + (conflicts.isEmpty ? "Не обнаружены эвристикой." : conflicts.joined(separator: "\n\n")))
            sections.append(Self.unreadSection(unread, missingFromIndex: missingFromIndex))
            return sections.joined(separator: "\n\n") + "\n"
        }
    }

    /// R49: the manual pass needs id, area, a recognizable prefix and the creation date;
    /// the full body stays one `memory_search` away. Decision is the user's, so nothing
    /// is archived or deleted here.
    static func unreadSection(_ items: [MemoryItem], missingFromIndex: [Int64]) -> String {
        guard !items.isEmpty else { return "## Никогда не читалось\nНе обнаружено." }
        let rows = items.map { item -> String in
            let body = item.content
                .replacingOccurrences(of: "\n", with: " ")
                .trimmingCharacters(in: .whitespacesAndNewlines)
            let snippet = body.count > 80 ? String(body.prefix(80)) + "…" : body
            return "- #\(item.id) [\(item.area)] \(item.createdAt): \(snippet)"
        }
        var section = "## Никогда не читалось\n"
            + "Всего: \(items.count). Разбор ручной: дубль, устаревшее или не находится по словам.\n"
            + rows.joined(separator: "\n")
        if !missingFromIndex.isEmpty {
            section += "\n\nНесинхронизированные с memory_fts: "
                + missingFromIndex.map { "#\($0)" }.joined(separator: ", ")
        }
        return section
    }

    private static func appendPair(_ pair: [MemoryItem], to groups: inout [[MemoryItem]]) {
        if let index = groups.firstIndex(where: { group in pair.allSatisfy { member in group.contains { $0.id == member.id } } }) {
            for member in pair where !groups[index].contains(where: { $0.id == member.id }) {
                groups[index].append(member)
            }
        } else {
            groups.append(pair)
        }
    }

    private static func reportSection(_ title: String, groups: [[MemoryItem]]) -> String {
        guard !groups.isEmpty else { return "## \(title)\nНе обнаружено." }
        let body = groups.map { group in
            "### Тема: \(group[0].area) · #\(group[0].id)\n" + group.map {
                "#\($0.id)\($0.pinned ? " [закреплено]" : ""): " + $0.content.replacingOccurrences(of: "\n", with: " ")
            }.joined(separator: "\n") + "\nПредложение сводки (экстрактивное, требует редактирования):\n" + group.map(\.content).joined(separator: "\n")
        }.joined(separator: "\n\n")
        return "## \(title)\n" + body
    }

    init(database: AppDatabase, backupDirectory: URL = AppPaths.backupsDirectory) {
        self.database = database
        self.backupDirectory = backupDirectory
    }

    /// Explicit consolidation only: preserve all source rows and a pre-change snapshot.
    func successor(of id: Int64) throws -> Int64? {
        try database.queue.read { db in
            try Int64.fetchOne(db, sql: """
                SELECT merged_into FROM memory WHERE id = ? AND merged_into IS NOT NULL
                UNION ALL SELECT id FROM memory WHERE supersedes_id = ? LIMIT 1
                """, arguments: [id, id])
        }
    }

    func merge(ids: [Int64], into summary: String, allowPinned: Bool = false) throws -> MemoryItem {
        let ids = Array(Set(ids)).sorted()
        let summary = summary.trimmingCharacters(in: .whitespacesAndNewlines)
        guard ids.count >= 2, !summary.isEmpty else {
            throw ConfigurationError.invalidArguments("Нужны минимум два id и непустая сводка.")
        }
        let placeholders = ids.map { _ in "?" }.joined(separator: ",")
        try AppPaths.ensureDirectory(backupDirectory)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: backupDirectory.path)
        let backup = backupDirectory.appendingPathComponent("memory-\(Int(Date().timeIntervalSince1970))-\(UUID().uuidString).db")
        let content = summary + "\n\nИсточники: " + ids.map { "#\($0)" }.joined(separator: ", ")
        let now = Timestamps.now()
        let mergedID: Int64 = try database.queue.writeWithoutTransaction { db in
            func sources() throws -> [MemoryItem] {
                let rows = try Row.fetchAll(db, sql: "SELECT * FROM memory WHERE id IN (\(placeholders)) AND \(Self.activeClause)", arguments: StatementArguments(ids))
                let items = rows.map(Self.item(from:))
                guard items.count == ids.count, Set(items.map(\.scope)).count == 1,
                      Set(items.map { $0.workspaceRoot ?? "" }).count == 1,
                      allowPinned || !items.contains(where: \.pinned) else {
                    throw ConfigurationError.invalidArguments("Источники должны быть активными, одной области и не закреплёнными без явного разрешения.")
                }
                return items
            }
            _ = try sources()
            try db.execute(sql: "VACUUM INTO ?", arguments: [backup.path])
            try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: backup.path)
            var id: Int64 = 0
            try db.inTransaction {
                let items = try sources()
                try db.execute(sql: """
                    INSERT INTO memory (scope, workspace_root, content, kind, area, tags,
                        source, pinned, content_hash, trust, importance, created_at,
                        updated_at)
                    VALUES (?, ?, ?, 'fact', ?, '[]', 'merge', ?, ?, 'extracted', ?, ?, ?)
                    """, arguments: [items[0].scope, items[0].workspaceRoot, content,
                        items[0].area, items.contains(where: \.pinned) ? 1 : 0,
                        Self.hash(content), items.map(\.importance).max() ?? 1, now, now])
                id = db.lastInsertedRowID
                try db.execute(sql: "UPDATE memory SET merged_into = ?, archived = 1 WHERE id IN (\(placeholders))",
                               arguments: StatementArguments([id] + ids))
                return .commit
            }
            return id
        }
        guard let item = try item(id: mergedID) else { throw ConfigurationError.invalidArguments("Сводная запись недоступна.") }
        return item
    }

    @discardableResult
    func add(
        _ content: String,
        kind: String = "fact",
        scope: String = "user",
        tags: [String] = [],
        source: String = "chat",
        pinned: Bool = false,
        contentHash: String? = nil,
        area: String = "fact",
        workspaceRoot: String? = nil,
        quote: String? = nil,
        quoteMessageID: String? = nil,
        quoteVerified: Bool = false,
        supersedesID: Int64? = nil,
        importance: Int = 1,
        trust: String? = nil,
        sourceClientID: String? = nil,
        quoteStart: Int? = nil,
        quoteEnd: Int? = nil,
        quoteHash: String? = nil,
        subject: String? = nil,
        acquisition: String = "user",
        meaningVerified: Bool = false,
        localOnly: Bool = false,
        claimType: String = "fact",
        observedAt: Date? = nil,
        validFrom: Date? = nil,
        validTo: Date? = nil
    ) throws -> MemoryItem {
        let content = content.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !content.isEmpty else {
            throw ConfigurationError.invalidArguments("Текст памяти не может быть пустым.")
        }
        let normalizedRoot = scope == "user" ? nil : workspaceRoot
        let workspaceRoot = normalizedRoot
        let resolvedTrust = trust ?? (quoteVerified ? "confirmed" : "unverified")
        if scope == "project", workspaceRoot == nil {
            throw ConfigurationError.invalidArguments(
                "Для scope=project нужен workspaceRoot: без проекта запись не к кому привязать."
            )
        }
        // B11: chatter and retellings are rejected here, before a row exists. This is
        // cheaper than cleaning memory afterwards and keeps the budget for real facts.
        if let rejection = MemoryQuality.rejection(for: content, source: source) {
            throw ConfigurationError.invalidArguments(rejection)
        }

        if let supersedesID {
            guard let old = try item(id: supersedesID) else {
                throw ConfigurationError.notFound("запись #\(supersedesID)")
            }
            guard old.scope == scope, (old.workspaceRoot ?? "") == (workspaceRoot ?? "") else {
                throw ConfigurationError.invalidArguments(
                    "Замена должна оставаться в той же области видимости, что и #\(supersedesID)."
                )
            }
        }

        // Exact content is the cheapest duplicate check; the fuzzy pass below still
        // catches paraphrases and is what the memory rules rely on.
        let hash = contentHash ?? Self.hash(content)
        // R33.2: a replacement is a new row by definition. Merging it into the record
        // it supersedes would erase the change it exists to record.
        // R60: only an exact duplicate may add a source. A fuzzy match means "similar",
        // which is not permission to rewrite what the old record says.
        if supersedesID == nil,
           let duplicate = try item(hash: hash, scope: scope, workspaceRoot: workspaceRoot) {
            let now = Timestamps.now()
            let mergedTags = tags.isEmpty ? duplicate.tags : Array(Set(duplicate.tags + tags)).sorted()
            let mergedPin = pinned || duplicate.pinned
            let mergedImportance = Self.mergedImportance(existing: duplicate.importance, incoming: importance)
            let tagsJSON = String(data: try JSONEncoder().encode(mergedTags), encoding: .utf8) ?? "[]"
            try database.queue.write { db in
                try db.execute(sql: """
                    UPDATE memory SET content = ?, kind = ?, area = ?, tags = ?, pinned = ?,
                        content_hash = ?, quote = COALESCE(?, quote),
                        quote_message_id = COALESCE(?, quote_message_id),
                        quote_verified = MAX(quote_verified, ?),
                        trust = CASE WHEN ? = 'confirmed' THEN 'confirmed' ELSE trust END,
                        source_client_id = COALESCE(source_client_id, ?),
                        quote_start = COALESCE(quote_start, ?),
                        quote_end = COALESCE(quote_end, ?),
                        quote_hash = COALESCE(quote_hash, ?),
                        subject = COALESCE(subject, ?),
                        importance = ?, updated_at = ?
                    WHERE id = ?
                    """, arguments: [
                        content, kind, area, tagsJSON, mergedPin ? 1 : 0, hash,
                        quote, quoteMessageID, quoteVerified ? 1 : 0,
                        resolvedTrust, sourceClientID, quoteStart, quoteEnd, quoteHash,
                        subject, mergedImportance, now, duplicate.id
                    ])
            }

            return MemoryItem(
                id: duplicate.id,
                scope: scope,
                content: content,
                kind: kind,
                tags: mergedTags,
                createdAt: duplicate.createdAt,
                pinned: mergedPin,
                hits: duplicate.hits,
                lastUsedAt: duplicate.lastUsedAt,
                area: area,
                quote: quote ?? duplicate.quote,
                workspaceRoot: workspaceRoot,
                trust: resolvedTrust,
                importance: mergedImportance
            )
        }

        let now = Timestamps.now()
        let entityID = try subject.map {
            try resolveEntity($0, scope: scope, workspaceRoot: workspaceRoot, now: now)
        }
        let observed = observedAt.map { ISO8601DateFormatter().string(from: $0) } ?? now
        let tagsJSON = String(
            data: try JSONEncoder().encode(tags),
            encoding: .utf8
        ) ?? "[]"

        let id: Int64 = try database.queue.write { db in
            try db.execute(sql: """
                INSERT INTO memory (scope, workspace_root, content, kind, area, tags, source,
                    pinned, content_hash, quote, quote_message_id, quote_verified,
                    trust, source_client_id, quote_start, quote_end, quote_hash, subject,
                    acquisition, meaning_verified, local_only, claim_type, observed_at,
                    valid_from, valid_to, entity_id, supersedes_id, importance, created_at,
                    updated_at)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """, arguments: [
                    scope, workspaceRoot, content, kind, area, tagsJSON, source,
                    pinned ? 1 : 0, hash, quote, quoteMessageID, quoteVerified ? 1 : 0,
                    resolvedTrust, sourceClientID, quoteStart, quoteEnd, quoteHash, subject,
                    acquisition, meaningVerified ? 1 : 0, localOnly ? 1 : 0, claimType,
                    observed,
                    validFrom.map { ISO8601DateFormatter().string(from: $0) },
                    validTo.map { ISO8601DateFormatter().string(from: $0) },
                    entityID, supersedesID, max(0, min(importance, 3)), now, now
                ])
            return db.lastInsertedRowID
        }

        // R60: no more "longest capitalised word is a person". Entities join only when
        // named explicitly; the old heuristic merged different people with one name.
        // R48: a replacement is a graph edge, not only a column. The walk skips it, but
        // the audit trail can now answer "what replaced this" without scanning columns.
        if let supersedesID {
            try? link(id, supersedesID, relation: MemoryRelation.supersedes.rawValue, directed: true)
        }

        return MemoryItem(
            id: id,
            scope: scope,
            content: content,
            kind: kind,
            tags: tags,
            createdAt: now,
            pinned: pinned,
            hits: 0,
            lastUsedAt: nil,
            area: area,
            quote: quote,
            workspaceRoot: workspaceRoot,
            trust: resolvedTrust,
            sourceClientID: sourceClientID,
            quoteStart: quoteStart,
            quoteEnd: quoteEnd,
            quoteHash: quoteHash,
            subject: subject,
            acquisition: acquisition,
            meaningVerified: meaningVerified,
            localOnly: localOnly,
            observedAt: observed,
            validFrom: validFrom.map { ISO8601DateFormatter().string(from: $0) },
            validTo: validTo.map { ISO8601DateFormatter().string(from: $0) },
            claimType: claimType,
            entityID: entityID
        )
    }

    /// One chunk of an indexed file.
    struct IndexedChunk: Sendable, Equatable {
        let text: String
        let hash: String
        var lineStart: Int? = nil
        var lineEnd: Int? = nil
        var ordinal: Int? = nil
    }

    /// Replaces the indexed chunks of one file in a single transaction.
    ///
    /// Unchanged chunks keep their row, so their vector is reused and nothing is
    /// re-embedded. Chunks that no longer exist in the file are deleted together with
    /// their vectors — otherwise an edited file would keep answering searches with the
    /// code it used to contain. Returns one id per incoming chunk, in the same order.
    @discardableResult
    func syncChunks(source: String, chunks: [IndexedChunk], tags: [String],
                    workspaceRoot: String? = nil) throws -> [Int64] {
        if chunks.isEmpty {
            // R71: an emptied file removes its chunks in the same transaction.
            try database.queue.write { db in
                let ids = try Int64.fetchAll(db, sql: """
                    SELECT id FROM memory WHERE scope = 'workspace' AND source = ?
                    """, arguments: [source])
                if !ids.isEmpty {
                    let placeholders = Array(repeating: "?", count: ids.count)
                        .joined(separator: ",")
                    try db.execute(sql: "DELETE FROM memory WHERE id IN (\(placeholders))",
                                   arguments: StatementArguments(ids))
                    try db.execute(
                        sql: "DELETE FROM embeddings WHERE ref_kind = 'memory' AND ref_id IN (\(placeholders))",
                        arguments: StatementArguments(ids.map(String.init))
                    )
                }
                try db.execute(sql: "DELETE FROM indexed_files WHERE path = ?",
                               arguments: [source])
            }
            return []
        }
        let now = Timestamps.now()
        let tagsJSON = String(data: try JSONEncoder().encode(tags), encoding: .utf8) ?? "[]"
        let hashes = Set(chunks.map(\.hash))

        return try database.queue.write { db in
            let existing = try Row.fetchAll(
                db,
                sql: "SELECT id, content_hash FROM memory WHERE scope = 'workspace' AND source = ?",
                arguments: [source]
            )

            var byHash: [String: Int64] = [:]
            var stale: [Int64] = []
            for row in existing {
                let id: Int64 = row["id"]
                let hash: String? = row["content_hash"]
                if let hash, hashes.contains(hash), byHash[hash] == nil {
                    byHash[hash] = id
                } else {
                    stale.append(id)
                }
            }

            if !stale.isEmpty {
                let placeholders = Array(repeating: "?", count: stale.count).joined(separator: ",")
                let arguments = StatementArguments(stale)
                try db.execute(
                    sql: "DELETE FROM memory WHERE id IN (\(placeholders))",
                    arguments: arguments
                )
                try db.execute(
                    sql: "DELETE FROM embeddings WHERE ref_kind = 'memory' AND ref_id IN (\(placeholders))",
                    arguments: StatementArguments(stale.map(String.init))
                )
            }

            var ids: [Int64] = []
            ids.reserveCapacity(chunks.count)
            for chunk in chunks {
                if let id = byHash[chunk.hash] {
                    ids.append(id)
                    continue
                }
                try db.execute(sql: """
                    INSERT INTO memory (scope, workspace_root, content, kind, tags, source,
                        pinned, content_hash, line_start, line_end, chunk_ordinal,
                        created_at, updated_at)
                    VALUES ('workspace', ?, ?, 'code', ?, ?, 0, ?, ?, ?, ?, ?, ?)
                    """, arguments: [workspaceRoot, chunk.text, tagsJSON, source,
                        chunk.hash, chunk.lineStart, chunk.lineEnd, chunk.ordinal,
                        now, now])
                let id = db.lastInsertedRowID
                byHash[chunk.hash] = id
                ids.append(id)
            }
            return ids
        }
    }

    func list(limit: Int = 100,
              visibility: MemoryVisibility = .all) throws -> [MemoryItem] {
        let visible = visibility.clause()
        return try database.queue.read { db in
            try Row.fetchAll(db, sql: """
                SELECT m.* FROM memory m WHERE \(visible.sql) ORDER BY m.id DESC LIMIT \(limit)
                """, arguments: StatementArguments(visible.arguments))
            .map(Self.item(from:))
        }
    }

    func recent(limit: Int = 30,
                visibility: MemoryVisibility = .all) throws -> [MemoryItem] {
        try list(limit: limit, visibility: visibility)
    }

    /// R32.2: what to look at when the question does not name anything searchable.
    /// Pinned records first (the user asked to keep them), then decisions from the last
    /// `days` — those are the ones an answer about "what we already did" usually needs.
    /// Never the whole memory: a list of everything is not an answer.
    func overview(limit: Int = 10, days: Int = 30,
                  visibility: MemoryVisibility = .personal) throws -> [MemoryItem] {
        let cutoff = ISO8601DateFormatter().string(
            from: Date().addingTimeInterval(-Double(days) * 86_400)
        )
        let visible = visibility.clause(alias: "m")
        return try database.queue.read { db in
            let pinned = try Row.fetchAll(db, sql: """
                SELECT m.* FROM memory m
                WHERE \(visible.sql) AND m.pinned = 1
                ORDER BY m.id DESC LIMIT \(limit)
                """, arguments: StatementArguments(visible.arguments)).map(Self.item(from:))

            let room = limit - pinned.count
            guard room > 0 else { return Array(pinned.prefix(limit)) }

            let decisions = try Row.fetchAll(db, sql: """
                SELECT m.* FROM memory m
                WHERE \(visible.sql) AND m.pinned = 0 AND m.area = 'decision'
                  AND m.created_at >= ?
                ORDER BY m.id DESC LIMIT \(room)
                """, arguments: StatementArguments(visible.arguments + [cutoff])
                ).map(Self.item(from:))

            return pinned + decisions
        }
    }

    /// R35.2: records written since a moment, active only. The weekly report counts
    /// what actually happened this week, not the whole history.
    func created(since stamp: String) async throws -> [MemoryItem] {
        try await database.queue.read { db in
            try Row.fetchAll(db, sql: """
                SELECT * FROM memory
                WHERE scope = 'user' AND created_at >= ? AND \(Self.activeClause)
                """, arguments: [stamp]).map(Self.item(from:))
        }
    }

    func count() throws -> Int {
        try database.queue.read { db in
            try Int.fetchOne(db, sql: "SELECT COUNT(*) FROM memory") ?? 0
        }
    }

    /// R33.2: a record replaced by a newer one stays on disk for the audit trail but is
    /// no longer current. Everything that answers a query filters through this.
    static let activeClause = """
        id NOT IN (SELECT supersedes_id FROM memory WHERE supersedes_id IS NOT NULL)
        AND merged_into IS NULL AND archived = 0
        """

    /// Marks `newID` as the replacement of `oldID`. Both rows stay; only the old one
    /// drops out of search and the prompt.
    func supersede(old: Int64, with newID: Int64) throws {
        guard old != newID else {
            throw ConfigurationError.invalidArguments("Запись не может заменять себя.")
        }
        guard let older = try item(id: old), let newer = try item(id: newID) else {
            throw ConfigurationError.notFound("одна из записей замены")
        }
        guard older.scope == newer.scope,
              (older.workspaceRoot ?? "") == (newer.workspaceRoot ?? "") else {
            throw ConfigurationError.invalidArguments("Замена должна быть в той же области.")
        }
        // The direction is new → old. A cycle exists if the old chain already reaches
        // the new record.
        var cursor: Int64? = old
        var visited = Set<Int64>()
        while let current = cursor, visited.insert(current).inserted {
            let next = try database.queue.read { db in
                try Int64.fetchOne(
                    db, sql: "SELECT supersedes_id FROM memory WHERE id = ?",
                    arguments: [current]
                )
            }
            if next == newID { throw ConfigurationError.invalidArguments("Цикл замены.") }
            cursor = next
        }
        try database.queue.write { db in
            try db.execute(
                sql: "UPDATE memory SET supersedes_id = ?, updated_at = ? WHERE id = ?",
                arguments: [old, Timestamps.now(), newID]
            )
        }
        try? link(newID, old, relation: MemoryRelation.supersedes.rawValue, directed: true)
    }

    /// R74: manual controls from the memory sheet. One record at a time; no bulk edits.
    func setPinned(id: Int64, pinned: Bool) throws {
        try database.queue.write { db in
            try db.execute(sql: "UPDATE memory SET pinned = ?, updated_at = ? WHERE id = ?",
                           arguments: [pinned ? 1 : 0, Timestamps.now(), id])
        }
    }

    func setImportance(id: Int64, importance: Int) throws {
        guard (0...3).contains(importance) else {
            throw ConfigurationError.invalidArguments("importance: 0...3")
        }
        if importance >= 2 {
            // A critical record must not be archived by age; demotion already skips it.
        }
        try database.queue.write { db in
            try db.execute(sql: "UPDATE memory SET importance = ?, updated_at = ? WHERE id = ?",
                           arguments: [importance, Timestamps.now(), id])
        }
    }

    /// R60: explicit entity identity. Aliases are added on purpose; equal display names
    /// in different scopes are not merged.
    @discardableResult
    func resolveEntity(_ canonical: String, scope: String = "user",
                       workspaceRoot: String? = nil, now: String? = nil) throws -> Int64 {
        let name = canonical.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty else { throw ConfigurationError.invalidArguments("Пустой subject.") }
        return try database.queue.write { db in
            if let id = try Int64.fetchOne(db, sql: """
                SELECT id FROM entities WHERE canonical = ? AND scope = ?
                  AND (workspace_root IS ?)
                """, arguments: [name, scope, workspaceRoot]) {
                return id
            }
            try db.execute(sql: """
                INSERT INTO entities (canonical, scope, workspace_root, created_at)
                VALUES (?, ?, ?, ?)
                """, arguments: [name, scope, workspaceRoot, now ?? Timestamps.now()])
            return db.lastInsertedRowID
        }
    }

    func addEntityAlias(_ entityID: Int64, alias: String) throws {
        let trimmed = alias.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        try database.queue.write { db in
            try db.execute(sql: """
                INSERT OR IGNORE INTO entity_aliases (alias, entity_id) VALUES (?, ?)
                """, arguments: [trimmed, entityID])
        }
    }

    /// Ambiguous aliases are not resolved to one entity.
    func entity(named name: String) throws -> Int64? {
        try database.queue.read { db in
            let ids = try Int64.fetchAll(db, sql: """
                SELECT id FROM entities WHERE canonical = ?
                UNION SELECT entity_id FROM entity_aliases WHERE alias = ?
                """, arguments: [name, name])
            return ids.count == 1 ? ids[0] : nil
        }
    }

    /// R60: "how it was then" is a different question from "how it is now". The as-of
    /// query includes superseded rows and honors observed/valid windows.
    func searchAt(_ query: String, at: Date, limit: Int = 8,
                  visibility: MemoryVisibility = .personal) throws -> [MemoryItem] {
        var historical = visibility
        historical.includeHistory = true
        let position = historical.clause(alias: "m")
        let stamp = at.ISO8601Format()
        let tokens = query.lowercased().split { !$0.isLetter && !$0.isNumber }
            .map(String.init)
        guard !tokens.isEmpty else { return [] }
        let match = tokens.map { "\"\($0)\"*" }.joined(separator: " OR ")
        return try database.queue.read { db in
            try Row.fetchAll(db, sql: """
                SELECT m.* FROM memory_fts
                JOIN memory m ON m.id = memory_fts.rowid
                WHERE memory_fts MATCH ? AND \(position.sql)
                  AND COALESCE(m.observed_at, m.created_at) <= ?
                  AND (m.valid_from IS NULL OR m.valid_from <= ?)
                  AND (m.valid_to IS NULL OR m.valid_to >= ?)
                ORDER BY rank LIMIT \(limit)
                """, arguments: StatementArguments(
                    [match] + position.arguments + [stamp, stamp, stamp]
                )).map(Self.item(from:))
        }
    }

    /// Memories injected into the prompt. R30.8: bounded by tokens, not by rows.
    ///
    /// Order is stable — the prompt groups by area, pinned first inside an area, then
    /// critical over ordinary — so the prefix stays byte-identical between turns and the
    /// provider can reuse its prompt cache. When the block does not fit, areas are served
    /// in prompt order and only the overflow at the end is dropped: the old `id ASC`
    /// limit hid the newest records. `relevance` (id → score) breaks ties inside an area
    /// for the current turn's query.
    func forPrompt(
        budgetTokens: Int = Tuning.memoryPromptBudgetTokens,
        relevance: [Int64: Double] = [:],
        visibility: MemoryVisibility = .personal,
        retrieve: (@Sendable (String, Int) async -> MemoryRetrieval)? = nil
    ) async throws -> [MemoryItem] {
        try await forPromptWithOverflow(
            budgetTokens: budgetTokens, relevance: relevance, visibility: visibility,
            retrieve: retrieve
        ).items
    }

    /// R34.1: the prompt says how many records did not fit. A block that silently drops
    /// half of what it knows reads as if that half never existed.
    ///
    /// R46: `query` does not reorder the stable block. It adds a separate, separately
    /// budgeted tail that answers the current question, so the provider's cached prefix
    /// is byte-identical while consecutive turns that differ only by the question still
    /// carry the right facts.
    func forPromptWithOverflow(
        budgetTokens: Int = Tuning.memoryPromptBudgetTokens,
        relevance: [Int64: Double] = [:],
        query: String = "",
        visibility: MemoryVisibility = .personal,
        retrieve: (@Sendable (String, Int) async -> MemoryRetrieval)? = nil
    ) async throws -> (items: [MemoryItem], omitted: Int, omittedByArea: [String: Int], queryItems: [MemoryItem], retrieval: MemoryRetrieval?) {
        let visible = visibility.clause(alias: "m")
        let stable = try await database.queue.read { db in
            // R30.3: corrections are always in the prompt, newest twenty of them; other
            // areas are bounded by the token budget. `scope = 'user'` keeps indexed
            // workspace chunks out of the prompt: they live in the same table.
            let lessons = try Row.fetchAll(db, sql: """
                SELECT m.* FROM memory m
                WHERE \(visible.sql) AND m.area = 'lessons' AND m.importance > 0
                  AND m.scope != 'workspace'
                ORDER BY m.id DESC LIMIT 20
                """, arguments: StatementArguments(visible.arguments))
                .map(Self.item(from:)).reversed() as [MemoryItem]
            let others = try Row.fetchAll(db, sql: """
                SELECT m.* FROM memory m
                WHERE \(visible.sql) AND m.area != 'lessons' AND m.importance > 0
                  AND m.scope != 'workspace'
                  AND (m.kind != 'fact' OR m.hits > 0 OR m.pinned = 1)
                """, arguments: StatementArguments(visible.arguments))
                .map(Self.item(from:))

            let priority = ["about", "preferences", "people", "routines", "decision", "fact"]
            let rank = Dictionary(
                uniqueKeysWithValues: priority.enumerated().map { ($1, $0) }
            )
            let ordered = others.sorted { left, right in
                let leftRank = rank[left.area] ?? priority.count
                let rightRank = rank[right.area] ?? priority.count
                if leftRank != rightRank { return leftRank < rightRank }
                if left.pinned != right.pinned { return left.pinned }
                // R47: inside one area a critical rule (`importance = 2`) sits above
                // ordinary facts. This is deterministic, so the prefix cache survives.
                if left.importance != right.importance { return left.importance > right.importance }
                let leftScore = relevance[left.id] ?? 0
                let rightScore = relevance[right.id] ?? 0
                if leftScore != rightScore { return leftScore > rightScore }
                return left.id < right.id
            }

            var result: [MemoryItem] = []
            var omitted = 0
            var omittedByArea: [String: Int] = [:]
            var used = 0
            for item in Array(lessons) + ordered {
                // R30.8: a record longer than the line limit is not chopped into the
                // prompt at random. When the turn has a query, such a record enters only
                // if search found it relevant; a pinned record always stays.
                let isLesson = item.area == "lessons"
                if !isLesson, !item.pinned, !relevance.isEmpty,
                   item.content.count > Tuning.memoryPromptBodyChars,
                   relevance[item.id] == nil {
                    continue
                }
                let cost = TokenEstimator.tokens(in: item.promptText)
                guard used + cost <= budgetTokens else {
                    omitted += 1
                    omittedByArea[item.area, default: 0] += 1
                    continue
                }
                result.append(item)
                used += cost
            }
            return (items: result, omitted: omitted, omittedByArea: omittedByArea)
        }

        var omittedByArea = stable.omittedByArea
        var queryItems: [MemoryItem] = []
        if !query.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            let section = try await querySection(
                for: query,
                excluding: Set(stable.items.map(\.id)),
                visibility: visibility,
                retrieve: retrieve
            )
            queryItems = section.items
            for (area, count) in section.omittedByArea {
                omittedByArea[area, default: 0] += count
            }
            return (
                stable.items, omittedByArea.values.reduce(0, +), omittedByArea,
                queryItems, section.retrieval
            )
        }
        return (
            stable.items, omittedByArea.values.reduce(0, +), omittedByArea,
            queryItems, nil
        )
    }

    /// R46: the tail of the memory block. Records come from the same ranked lexical
    /// search `memory_search` uses, so "relevance to the question" is real and not a
    /// substring guess. The section has its own token budget and never repeats a record
    /// that is already in the stable block.
    func querySection(
        for query: String,
        excluding excludedIDs: Set<Int64>,
        budgetTokens: Int = Tuning.memoryQuerySectionTokens,
        limit: Int = Tuning.memoryQuerySectionLimit,
        visibility: MemoryVisibility = .personal,
        retrieve: (@Sendable (String, Int) async -> MemoryRetrieval)? = nil
    ) async throws -> MemoryQuerySection {
        let normalized = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !normalized.isEmpty else {
            return MemoryQuerySection(
                items: [], omittedByArea: [:], mode: .query, reason: "пустой запрос",
                incomplete: false, sourceIDs: [], retrieval: nil
            )
        }
        let ranked: MemoryRetrieval
        if let retrieve {
            ranked = await retrieve(normalized, max(limit * 3, limit))
        } else {
            do {
                let hits = try search(
                    normalized, limit: max(limit * 3, limit), fallback: false,
                    visibility: visibility
                )
                ranked = MemoryRetrieval(
                    items: hits, mode: .query, reason: "лексический поиск",
                    incomplete: false,
                    scores: Dictionary(uniqueKeysWithValues: hits.enumerated().map {
                        ($0.element.id, 1 / Double($0.offset + 1))
                    })
                )
            } catch {
                ranked = .unavailable(error.localizedDescription)
            }
        }
        // R58: no recent fallback. An unavailable or empty search is answered as such.
        let candidates = ranked.items
            .filter { item in
                item.area != "lessons"
                    && item.importance > 0
                    && !excludedIDs.contains(item.id)
            }
            .prefix(limit)

        var items: [MemoryItem] = []
        var omittedByArea: [String: Int] = [:]
        var used = 0
        for item in candidates {
            let cost = TokenEstimator.tokens(in: item.promptText)
            guard used + cost <= budgetTokens else {
                omittedByArea[item.area, default: 0] += 1
                continue
            }
            items.append(item)
            used += cost
        }
        return MemoryQuerySection(
            items: items, omittedByArea: omittedByArea, mode: ranked.mode,
            reason: ranked.reason, incomplete: ranked.incomplete,
            sourceIDs: items.map(\.id), retrieval: ranked
        )
    }

    /// R30.8: records created before the hash column was added were invisible to the
    /// exact-duplicate check, so `memory_add` could not recognise what was already saved.
    /// Backfill runs at launch and is idempotent.
    @discardableResult
    func backfillContentHashes() throws -> Int {
        try database.queue.write { db in
            let rows = try Row.fetchAll(
                db,
                sql: "SELECT id, content FROM memory WHERE content_hash IS NULL OR content_hash = ''"
            )
            for row in rows {
                let content: String = row["content"]
                let id: Int64 = row["id"]
                try db.execute(
                    sql: "UPDATE memory SET content_hash = ? WHERE id = ?",
                    arguments: [Self.hash(content), id]
                )
            }
            return rows.count
        }
    }

    enum EventKind: String, Sendable {
        /// Put into the prompt. An exposure is not evidence that the fact helped.
        case exposed
        /// Returned by an explicit search.
        case retrieved
        /// The answer used this record as a source.
        case cited
        /// The user confirmed the record was useful.
        case used
        case feedbackCorrect = "feedback_correct"
        case feedbackIncorrect = "feedback_incorrect"

        var protectsFromHousekeeping: Bool {
            [.cited, .used, .feedbackCorrect].contains(self)
        }
    }

    /// Legacy `hits` stays an exposure counter; usefulness lives in `memory_events`.
    func touch(ids: [Int64], kind: EventKind = .exposed,
               requestID: String? = nil) throws {
        guard !ids.isEmpty else { return }
        let now = Timestamps.now()
        try database.queue.write { db in
            for id in ids {
                try db.execute(sql: """
                    INSERT INTO memory_events (memory_id, kind, request_id, at)
                    VALUES (?, ?, ?, ?)
                    """, arguments: [id, kind.rawValue, requestID, now])
                if kind == .exposed || kind == .retrieved {
                    try db.execute(sql: """
                        UPDATE memory SET hits = hits + 1, last_used_at = ?
                        WHERE id = ?
                        """, arguments: [now, id])
                } else {
                    try db.execute(sql: """
                        UPDATE memory SET last_used_at = ? WHERE id = ?
                        """, arguments: [now, id])
                }
            }
        }
    }

    /// R61: explicit feedback never raises popularity. It changes trust, and a correction
    /// replaces the wrong record instead of incrementing a counter.
    func feedback(
        id: Int64, verdict: String, correction: String? = nil
    ) async throws -> MemoryItem? {
        guard let existing = try item(id: id) else {
            throw ConfigurationError.notFound("запись #\(id)")
        }
        let kind: EventKind
        let trust: String
        switch verdict {
        case "correct": kind = .feedbackCorrect; trust = "confirmed"
        case "incorrect": kind = .feedbackIncorrect; trust = "incorrect"
        case "stale": kind = .feedbackIncorrect; trust = "stale"
        default:
            throw ConfigurationError.invalidArguments("verdict: correct | incorrect | stale")
        }
        try await database.queue.write { db in
            try db.execute(sql: """
                INSERT INTO memory_events (memory_id, kind, request_id, at, reason)
                VALUES (?, ?, NULL, ?, ?)
                """, arguments: [id, kind.rawValue, Timestamps.now(), verdict])
            try db.execute(sql: "UPDATE memory SET trust = ? WHERE id = ?",
                           arguments: [trust, id])
        }
        let correction = correction?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        if verdict == "incorrect", !correction.isEmpty {
            return try await add(
                correction, kind: existing.kind, scope: existing.scope, tags: existing.tags,
                source: "chat", pinned: existing.pinned, contentHash: UUID().uuidString,
                area: existing.area, workspaceRoot: existing.workspaceRoot,
                quote: correction, quoteMessageID: nil, quoteVerified: true,
                supersedesID: existing.id, importance: existing.importance,
                trust: "confirmed"
            )
        }
        return try item(id: id)
    }

    func events(for id: Int64, limit: Int = 50) throws -> [(kind: String, at: String)] {
        try database.queue.read { db in
            try Row.fetchAll(db, sql: """
                SELECT kind, at FROM memory_events WHERE memory_id = ?
                ORDER BY id DESC LIMIT \(limit)
                """, arguments: [id]).map { (kind: $0["kind"], at: $0["at"]) }
        }
    }

    /// R59: idempotency key for background extraction: one fact per source quote.
    func sourceExists(clientID: String, quoteHash: String) throws -> Bool {
        try database.queue.read { db in
            let exists = try Int.fetchOne(db, sql: """
                SELECT COUNT(*) FROM memory
                WHERE source_client_id = ? AND quote_hash = ?
                """, arguments: [clientID, quoteHash]) ?? 0
            let tombstoned = try Int.fetchOne(db, sql: """
                SELECT COUNT(*) FROM memory_tombstones
                WHERE source_client_id = ? AND quote_hash = ?
                """, arguments: [clientID, quoteHash]) ?? 0
            return exists + tombstoned
        } > 0
    }

    /// R60: deletes the row and every derived artefact, and leaves a hash-only
    /// tombstone so extraction, re-index and restore cannot bring it back.
    func avoid(ids: [Int64], reason: String = "не использовать") throws {
        guard !ids.isEmpty else { return }
        try database.queue.write { db in
            for id in ids {
                try db.execute(sql: "UPDATE memory SET archived = 1, trust = 'stale' WHERE id = ?",
                               arguments: [id])
                try db.execute(sql: """
                    INSERT INTO memory_events (memory_id, kind, request_id, at, reason)
                    VALUES (?, 'feedback_incorrect', NULL, ?, ?)
                    """, arguments: [id, Timestamps.now(), reason])
            }
        }
    }

    /// R60: called at launch and after a supported restore. Old rows matching a
    /// tombstone are removed; the tombstone itself is never deleted automatically.
    @discardableResult
    func applyTombstones() throws -> Int {
        let removed = try database.queue.write { db -> Int in
            let rows = try Row.fetchAll(db, sql: """
                SELECT m.id FROM memory m WHERE EXISTS (
                    SELECT 1 FROM memory_tombstones t
                    WHERE (t.content_hash IS NOT NULL AND t.content_hash = m.content_hash)
                       OR (t.source_client_id IS NOT NULL AND t.source_client_id = m.source_client_id
                           AND t.quote_hash IS NOT NULL AND t.quote_hash = m.quote_hash)
                )
                """)
            for row in rows {
                let id: Int64 = row["id"]
                if let previous = try Int64.fetchOne(
                    db, sql: "SELECT supersedes_id FROM memory WHERE id = ?", arguments: [id]
                ) {
                    try db.execute(sql: """
                        UPDATE memory SET archived = 1, trust = 'stale' WHERE id = ?
                        """, arguments: [previous])
                }
                try db.execute(sql: "DELETE FROM memory WHERE id = ?", arguments: [id])
                try db.execute(sql: """
                    DELETE FROM embeddings WHERE ref_kind = 'memory' AND ref_id = ?
                    """, arguments: [String(row["id"] as Int64)])
            }
            return rows.count
        }
        return removed
    }

    /// R71: stale sources are removed only after a complete scan.
    @discardableResult
    func removeSources(_ sources: Set<String>) throws -> Int {
        guard !sources.isEmpty else { return 0 }
        return try database.queue.write { db in
            var removed = 0
            for source in sources {
                let ids = try Int64.fetchAll(db, sql: """
                    SELECT id FROM memory WHERE scope = 'workspace' AND source = ?
                    """, arguments: [source])
                if !ids.isEmpty {
                    let placeholders = Array(repeating: "?", count: ids.count)
                        .joined(separator: ",")
                    try db.execute(sql: "DELETE FROM memory WHERE id IN (\(placeholders))",
                                   arguments: StatementArguments(ids))
                    try db.execute(
                        sql: "DELETE FROM embeddings WHERE ref_kind = 'memory' AND ref_id IN (\(placeholders))",
                        arguments: StatementArguments(ids.map(String.init))
                    )
                    removed += ids.count
                }
                try db.execute(sql: "DELETE FROM indexed_files WHERE path = ?",
                               arguments: [source])
            }
            return removed
        }
    }

    /// Explicit forget: deletes by id or by search query. Pinned records survive a query unless forced.
    @discardableResult
    /// R62: the exact rows a forget would remove. A destructive search never falls back
    /// to "recent" records: a miss must delete nothing.
    func forgetPreview(query: String, force: Bool = false,
                       visibility: MemoryVisibility = .personal) throws -> [MemoryItem] {
        let normalized = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !normalized.isEmpty else {
            throw ConfigurationError.invalidArguments("Нужно, что забыть: текст или id.")
        }
        let idText = normalized.hasPrefix("#") ? String(normalized.dropFirst()) : normalized
        if let id = Int64(idText) {
            return try item(id: id).map { [$0] } ?? []
        }
        return try search(normalized, limit: 5, fallback: false, visibility: visibility)
            .filter { force || !$0.pinned }
    }

    func forget(query: String, force: Bool = false,
                visibility: MemoryVisibility = .personal) throws -> [MemoryItem] {
        let matches = try forgetPreview(query: query, force: force, visibility: visibility)
        for match in matches {
            try delete(id: match.id)
        }
        return matches
    }

    /// Keep unused history readable by id; housekeeping never deletes these rows.
    @discardableResult
    func pruneUnused(olderThanDays days: Int = 90, dryRun: Bool = false) throws -> Int {
        let cutoff = ISO8601DateFormatter().string(
            from: Date().addingTimeInterval(-Double(days) * 86_400)
        )
        let selection = """
            pinned = 0 AND archived = 0 AND importance < 2
              AND area != 'decision' AND trust != 'confirmed'
              AND COALESCE(last_used_at, updated_at) < ?
              AND NOT EXISTS (
                  SELECT 1 FROM memory_events e WHERE e.memory_id = memory.id
                    AND e.kind IN ('cited', 'used', 'feedback_correct')
              )
            """
        return try database.queue.write { db in
            if dryRun {
                return try Int.fetchOne(db, sql: """
                    SELECT COUNT(*) FROM memory WHERE \(selection)
                    """, arguments: [cutoff]) ?? 0
            }
            try db.execute(sql: "UPDATE memory SET archived = 1 WHERE \(selection)",
                           arguments: [cutoff])
            return db.changesCount
        }
    }

    /// R61: archiving is reversible.
    @discardableResult
    func unarchive(id: Int64) throws -> Bool {
        try database.queue.write { db in
            try db.execute(sql: "UPDATE memory SET archived = 0 WHERE id = ?",
                           arguments: [id])
            return db.changesCount > 0
        }
    }

    // MARK: - Links (R33.1)

    /// One edge, usually stored as two rows so a lookup is a plain index read.
    ///
    /// R48: `supersedes` is directional (replacement → replaced) and is stored one way;
    /// the rest of the vocabulary is undirected. Unknown relation names are rejected
    /// here instead of silently entering the graph as dead vocabulary.
    func link(_ a: Int64, _ b: Int64, relation: String = "related", directed: Bool = false) throws {
        guard a != b else { return }
        guard MemoryRelation(rawValue: relation) != nil else {
            throw ConfigurationError.invalidArguments(
                "Неизвестная связь '\(relation)': "
                    + MemoryRelation.allCases.map(\.rawValue).joined(separator: " | ")
            )
        }
        let now = Timestamps.now()
        let pairs = directed ? [(a, b)] : [(a, b), (b, a)]
        try database.queue.write { db in
            for (from, to) in pairs {
                try db.execute(sql: """
                    INSERT OR IGNORE INTO memory_links (from_id, to_id, relation, created_at)
                    VALUES (?, ?, ?, ?)
                    """, arguments: [from, to, relation, now])
            }
        }
    }

    func unlink(_ a: Int64, _ b: Int64) throws {
        try database.queue.write { db in
            try db.execute(
                sql: "DELETE FROM memory_links WHERE (from_id = ? AND to_id = ?) OR (from_id = ? AND to_id = ?)",
                arguments: [a, b, b, a]
            )
        }
    }

    /// Neighbours of the given records, as `neighbour -> seed`. The caller decides how
    /// much a link is worth; this only reports the graph. R48: `supersedes` is not
    /// followed — it points at the outdated record, which must not come back as a hit.
    func neighbours(
        of ids: [Int64],
        excluding excludedRelations: Set<String> = MemoryRelation.notTraversed
    ) -> [Int64: Int64] {
        guard !ids.isEmpty else { return [:] }
        let placeholders = Array(repeating: "?", count: ids.count).joined(separator: ",")
        let rows = (try? database.queue.read { db in
            try Row.fetchAll(
                db,
                sql: """
                    SELECT from_id, to_id, relation FROM memory_links
                    WHERE from_id IN (\(placeholders))
                    """,
                arguments: StatementArguments(ids)
            )
        }) ?? []
        var result: [Int64: Int64] = [:]
        for row in rows {
            let relation: String = row["relation"]
            guard !excludedRelations.contains(relation) else { continue }
            let from: Int64 = row["from_id"]
            let to: Int64 = row["to_id"]
            if result[to] == nil { result[to] = from }
        }
        return result
    }

    /// R33.1: after a fact is saved, link it to the people it names. A person record's
    /// name is the longest capitalised word in its content; the check is deliberately
    /// simple and local, so it never invents a link the text does not support.
    func autoLinkPerson(id: Int64, content: String, area: String) throws {
        guard area != "people" else { return }
        let people = try database.queue.read { db in
            try Row.fetchAll(db, sql: """
                SELECT id, content FROM memory
                WHERE scope = 'user' AND area = 'people' AND id != ?
                """, arguments: [id])
        }
        let lowercased = content.lowercased()
        for row in people {
            let personID: Int64 = row["id"]
            let personContent: String = row["content"]
            guard let name = Self.personName(personContent), name.count >= 3 else { continue }
            if lowercased.contains(name.lowercased()) {
                try link(id, personID, relation: "about")
            }
        }
    }

    /// The longest word that starts with a capital letter. Good enough for a name in a
    /// one-line record, and it never matches a pronoun or a lowercase verb.
    static func personName(_ text: String) -> String? {
        let words = text.split { !$0.isLetter && $0 != "-" }
        return words
            .filter { $0.count >= 3 && $0.first?.isUppercase == true }
            .max { $0.count < $1.count }
            .map(String.init)
    }

    /// R34.2: the numbers behind `memory_stats`. Counted from the active records only:
    /// a superseded row is history, not memory.
    func stats(now: Date = Date()) throws -> MemoryStats {
        let items = try database.queue.read { db in
            try Row.fetchAll(db, sql: """
                SELECT * FROM memory WHERE scope = 'user' AND \(Self.activeClause)
                """).map(Self.item(from:))
        }
        let gcCutoff = ISO8601DateFormatter().string(
            from: now.addingTimeInterval(-150 * 86_400)
        )
        var byArea: [String: Int] = [:]
        var pinned = 0
        var unverified = 0
        var neverUsed = 0
        var gcSoon = 0
        for item in items {
            byArea[item.area, default: 0] += 1
            if item.pinned { pinned += 1 }
            if item.trust == "unverified"
                && (item.importance == 0 || item.tags.contains("unverified")) {
                unverified += 1
            }
            if item.hits == 0 { neverUsed += 1 }
            let stamp = item.lastUsedAt ?? item.updatedAt
            if item.importance == 0, !item.pinned, item.hits == 0, stamp < gcCutoff {
                gcSoon += 1
            }
        }
        return MemoryStats(
            byArea: byArea,
            pinned: pinned,
            unverified: unverified,
            contradictions: MemoryContradiction.marks(items).count,
            gcSoon: gcSoon,
            neverUsed: neverUsed,
            archived: try database.queue.read { db in
                try Int.fetchOne(db, sql: "SELECT COUNT(*) FROM memory WHERE scope = 'user' AND archived = 1") ?? 0
            }
        )
    }

    /// B6: a record nobody has ever read is ballast in a budget that is already full.
    /// After 30 days it stops entering the prompt (`importance = 0`); it is not deleted
    /// and `memory_search` still finds it. Pinned records, lessons and critical records
    /// (`importance = 2`) are exempt: the user asked for those or marked them as rules.
    @discardableResult
    func demoteUnread(now: Date = Date(), olderThanDays: Int = 30) throws -> Int {
        let cutoff = ISO8601DateFormatter().string(
            from: now.addingTimeInterval(-Double(olderThanDays) * 86_400)
        )
        return try database.queue.write { db in
            try db.execute(sql: """
                UPDATE memory SET importance = 0, updated_at = ?
                WHERE pinned = 0 AND importance > 0 AND importance < 2
                  AND area NOT IN ('lessons', 'decision')
                  AND trust != 'confirmed'
                  AND created_at < ?
                  AND NOT EXISTS (
                      SELECT 1 FROM memory_events e WHERE e.memory_id = memory.id
                        AND e.kind IN ('cited', 'used', 'feedback_correct')
                  )
                """, arguments: [Timestamps.now(), cutoff])
            return db.changesCount
        }
    }

    /// R33.3: the only automatic deletion. A record is collected when it is worthless by
    /// its own marker (`importance = 0`), never used, not pinned and untouched for half a
    /// year. Everything else — including every record saved before the column existed,
    /// which defaults to 1 — is left alone on purpose.
    @discardableResult
    func gc(now: Date = Date(), olderThanDays: Int = 180,
            allowPermanentDelete: Bool = false) throws -> Int {
        let cutoff = ISO8601DateFormatter().string(
            from: now.addingTimeInterval(-Double(olderThanDays) * 86_400)
        )
        let selection = """
            importance = 0 AND pinned = 0 AND trust != 'confirmed'
              AND COALESCE(last_used_at, updated_at) < ?
              AND NOT EXISTS (
                  SELECT 1 FROM memory_events e WHERE e.memory_id = memory.id
                    AND e.kind IN ('cited', 'used', 'feedback_correct')
              )
            """
        let removed = try database.queue.write { db in
            if allowPermanentDelete {
                try db.execute(sql: "DELETE FROM memory WHERE \(selection)",
                               arguments: [cutoff])
            } else {
                // R61: user knowledge is archived by default; deletion needs an explicit
                // retention decision, not just importance = 0.
                try db.execute(sql: "UPDATE memory SET archived = 1 WHERE \(selection)",
                               arguments: [cutoff])
            }
            return db.changesCount
        }
        if removed > 0, allowPermanentDelete {
            try pruneOrphanEmbeddings()
        }
        return removed
    }

    /// R47: three levels with explicit meaning.
    ///
    /// A later write only moves a record when it says so. `0` is an explicit downgrade
    /// (an unverified claim), `2` is an explicit promotion (safety rule, credentials,
    /// "never do"), and the default `1` leaves the existing level alone. Plain `min`
    /// would erase a critical mark on the next restatement; plain `max` would turn a
    /// correction back into a trusted fact.
    static func mergedImportance(existing: Int, incoming: Int) -> Int {
        switch incoming {
        case 0: return 0
        case 2...: return max(existing, min(incoming, 3))
        default: return max(0, min(existing, 3))
        }
    }

    /// Stable content hash used for deduplication and for reusing embeddings.
    /// Swift's `Hasher` is randomly seeded per process, so it cannot be persisted.
    nonisolated static func hash(_ text: String) -> String {
        SHA256.hash(data: Data(text.utf8))
            .map { String(format: "%02x", $0) }
            .joined()
    }

    /// B8: a retried `memory_add` that already landed. The first attempt may have
    /// timed out after the row was written; asking again must return that row instead of
    /// creating a second one or failing again.
    func replacement(content: String, supersedesID: Int64) throws -> MemoryItem? {
        let hash = Self.hash(content)
        return try database.queue.read { db in
            try Row.fetchOne(db, sql: """
                SELECT * FROM memory WHERE content_hash = ? AND supersedes_id = ? LIMIT 1
                """, arguments: [hash, supersedesID]).map(Self.item(from:))
        }
    }

    func item(hash: String, scope: String? = nil,
              workspaceRoot: String? = nil) throws -> MemoryItem? {
        try database.queue.read { db in
            try Row.fetchOne(
                db,
                sql: """
                    SELECT * FROM memory WHERE content_hash = ?
                      AND (? IS NULL OR scope = ?)
                      AND (? IS NULL OR workspace_root = ?)
                      AND \(Self.activeClause)
                    ORDER BY id DESC LIMIT 1
                    """,
                arguments: [hash, scope, scope, workspaceRoot, workspaceRoot]
            ).map(Self.item(from:))
        }
    }

    /// Batch lookup for search results: one query instead of one per hit.
    func items(ids: [Int64],
               visibility: MemoryVisibility = .all) -> [Int64: MemoryItem] {
        guard !ids.isEmpty else { return [:] }
        let placeholders = Array(repeating: "?", count: ids.count).joined(separator: ",")
        let visible = visibility.clause(alias: "m")
        return (try? database.queue.read { db in
            try Row.fetchAll(
                db,
                sql: "SELECT m.* FROM memory m WHERE m.id IN (\(placeholders)) "
                    + "AND \(visible.sql)",
                arguments: StatementArguments({
                    var values: [DatabaseValueConvertible?] = ids
                    values.append(contentsOf: visible.arguments)
                    return values
                }())
            )
            .reduce(into: [Int64: MemoryItem]()) { result, row in
                let item = Self.item(from: row)
                result[item.id] = item
            }
        }) ?? [:]
    }

    /// Removes index rows pointing at memories that no longer exist.
    func pruneOrphanEmbeddings() throws {
        try database.queue.write { db in
            try db.execute(sql: """
                DELETE FROM embeddings
                WHERE ref_kind = 'memory'
                  AND ref_id NOT IN (SELECT CAST(id AS TEXT) FROM memory)
                """)
        }
    }

    func search(_ query: String, limit: Int = 12, fallback: Bool = true,
                visibility: MemoryVisibility = .personal) throws -> [MemoryItem] {
        let normalized = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !normalized.isEmpty else {
            return try recent(limit: limit, visibility: visibility)
        }

        let tokens = normalized
            .lowercased()
            .components(separatedBy: CharacterSet.alphanumerics.inverted)
            .filter { !$0.isEmpty }

        guard !tokens.isEmpty else {
            return []
        }

        let match = tokens.map { "\"\($0)\"*" }.joined(separator: " OR ")
        let visible = visibility.clause(alias: "m")

        do {
            let ranked: [MemoryItem] = try database.queue.read { db in
                // Read more than asked: the priors can move a record a few positions,
                // and cutting to `limit` before ranking would hide the candidates the
                // priors exist to promote (P34).
                let rows = try Row.fetchAll(db, sql: """
                    SELECT m.*, bm25(memory_fts) AS rank
                    FROM memory_fts
                    JOIN memory m ON m.id = memory_fts.rowid
                    WHERE memory_fts MATCH ? AND \(visible.sql)
                    ORDER BY rank
                    LIMIT \(limit * 4)
                    """, arguments: StatementArguments([match] + visible.arguments))

                let now = Date()
                let formatter = ISO8601DateFormatter()
                // B12: a question about the past does not punish old records.
                let past = MemoryRanker.isPastQuestion(query)
                let items = rows.map { row -> MemoryItem in
                    var item = Self.item(from: row)
                    let stamp = item.lastUsedAt ?? item.createdAt
                    let lastUsed = formatter.date(from: stamp)
                    item.score = MemoryRanker.score(
                        relevance: MemoryRanker.relevance(bm25: row["rank"]),
                        hits: item.hits,
                        lastUsed: lastUsed,
                        now: now,
                        importance: item.importance,
                        isPastQuestion: past
                    )
                    return item
                }
                return items.sorted {
                    let left = $0.score ?? 0
                    let right = $1.score ?? 0
                    return left == right ? $0.id < $1.id : left > right
                }
            }
            // B12: an empty result is a dead end for the agent. When nothing matched,
            // the last two days are what it most likely wanted anyway.
            if ranked.isEmpty {
                return fallback
                    ? try recent(sinceHours: 48, limit: limit, visibility: visibility) : []
            }
            return expanded(Array(ranked.prefix(limit)), limit: limit,
                            visibility: visibility)
        } catch {
            return fallback ? try list(limit: limit, visibility: visibility) : []
        }
    }

    /// R48: one hop from the records a word actually matched. A linked fact may share no
    /// words with the question, so it can only arrive through the graph. The edge is
    /// worth `linkWeight` of the seed's score, and `supersedes` is not followed — that
    /// edge leads back to the record the current one replaced.
    private func expanded(_ seeds: [MemoryItem], limit: Int,
                          visibility: MemoryVisibility = .personal) -> [MemoryItem] {
        guard !seeds.isEmpty else { return [] }
        let seedScores = Dictionary(uniqueKeysWithValues: seeds.map { ($0.id, $0.score ?? 0) })
        let present = Set(seeds.map(\.id))
        let neighbours = neighbours(of: seeds.map(\.id))
        let missing = neighbours.keys.filter { !present.contains($0) }
        guard !missing.isEmpty else { return seeds }
        let resolved = items(ids: Array(missing), visibility: visibility)

        var result = seeds
        for (neighbour, seed) in neighbours {
            guard !present.contains(neighbour), var item = resolved[neighbour] else { continue }
            item.score = (seedScores[seed] ?? 0) * Self.linkWeight
            result.append(item)
        }
        return Array(result.sorted {
            let left = $0.score ?? 0
            let right = $1.score ?? 0
            return left == right ? $0.id < $1.id : left > right
        }.prefix(limit))
    }

    /// B12: the fallback list. Active records written or used in the last `hours`,
    /// newest first; empty when the window has nothing.
    func recent(sinceHours hours: Int, limit: Int = 10,
                visibility: MemoryVisibility = .personal) throws -> [MemoryItem] {
        let cutoff = ISO8601DateFormatter().string(
            from: Date().addingTimeInterval(-Double(hours) * 3_600)
        )
        let visible = visibility.clause(alias: "m")
        return try database.queue.read { db in
            try Row.fetchAll(db, sql: """
                SELECT m.* FROM memory m
                WHERE \(visible.sql) AND m.importance > 0
                  AND COALESCE(m.last_used_at, m.created_at) >= ?
                ORDER BY m.id DESC LIMIT \(limit)
                """, arguments: StatementArguments(visible.arguments + [cutoff]))
                .map(Self.item(from:))
        }
    }

    /// R33.2: records that already say roughly the same thing in the same area. The
    /// tool asks before writing instead of merging silently: a restated fact and a
    /// corrected fact look identical to a word-overlap score, and only the user knows
    /// which one it is.
    func similar(text: String, area: String, limit: Int = 3, threshold: Double = 0.35,
                 scope: String = "user", workspaceRoot: String? = nil) throws -> [MemoryItem] {
        let incoming = Self.tokenSet(text)
        guard !incoming.isEmpty else { return [] }

        let candidates = try database.queue.read { db in
            try Row.fetchAll(db, sql: """
                SELECT * FROM memory
                WHERE scope = ? AND (? IS NULL OR workspace_root = ?)
                  AND area = ? AND \(Self.activeClause)
                ORDER BY id DESC LIMIT 400
                """, arguments: [scope, workspaceRoot, workspaceRoot, area])
            .map(Self.item(from:))
        }

        return candidates
            .map { (item: $0, score: Self.jaccard(incoming, Self.tokenSet($0.content))) }
            .filter { $0.score >= threshold }
            .sorted { $0.score > $1.score }
            .prefix(limit)
            .map(\.item)
    }

    /// B16: a shared template is not a shared fact.
    ///
    /// B14 raised the similarity cutoff to 0.7, but "Сервер альфа на Ubuntu 24.04" and
    /// "Сервер бета на Ubuntu 24.04" score 0.714 — above any cutoff that still catches a
    /// restatement — and they are two different machines. Merging overwrites `content`,
    /// so one of them is silently lost. Similarity cannot separate "same fact reworded"
    /// from "different subject, same wording", because the difference is exactly one
    /// word in both cases.
    ///
    /// The rule is therefore structural, not numeric: two records are the same fact only
    /// when they carry the same content words. Stopwords may differ ("на"/"в", word
    /// order), negations never count as stopwords, and any content word present in one
    /// text and absent in the other — a name, a number, a version, a path — keeps the
    /// records apart.
    ///
    /// The cost is the other direction: two paraphrases with different vocabulary stay
    /// as two rows instead of one. That is the safe failure: a duplicate costs prompt
    /// budget, a lost fact costs correctness.
    static let stopwords: Set<String> = [
        // Russian function words. Negations (не, ни, нет) are deliberately absent: they
        // carry meaning, and dropping them would merge "работает" with "не работает".
        "на", "в", "во", "и", "с", "со", "по", "для", "от", "у", "к", "ко", "о", "об",
        "из", "за", "при", "или", "а", "но", "же", "ли", "бы", "то", "как", "это",
        "его", "её", "ее", "их", "он", "она", "оно", "они", "мы", "вы", "я", "ты",
        "свой", "своя", "своё", "свое", "свои", "этот", "эта", "эти", "тот", "та", "те",
        "весь", "вся", "всё", "все", "был", "была", "было", "были", "быть", "будет",
        "уже", "ещё", "еще", "тоже", "также", "очень", "просто", "именно", "так",
        "там", "тут", "сейчас", "теперь", "всегда", "обычно", "чтобы", "если", "где",
        "чем", "кто", "потому", "поэтому", "затем", "потом",
        // English function words.
        "the", "an", "of", "in", "on", "to", "for", "and", "or", "is", "are", "was",
        "were", "it", "this", "that", "with", "by", "at", "from", "as", "be", "been",
        "has", "have", "had", "will", "would", "can", "could"
    ]

    /// Word tokens with the function words removed. Two texts with equal content tokens
    /// state the same thing, whatever their word order and prepositions.
    static func contentTokens(_ text: String) -> Set<String> {
        tokenSet(text).subtracting(stopwords)
    }

    /// A record that states the same fact. Equality of content words, not a similarity
    /// score: see `stopwords` for why a score cannot decide this.
    private func nearDuplicate(of text: String, scope: String,
                               workspaceRoot: String? = nil) throws -> MemoryItem? {
        let incoming = Self.tokenSet(text)
        guard !incoming.isEmpty else { return nil }
        let incomingContent = Self.contentTokens(text)

        let candidates = try database.queue.read { db in
            try Row.fetchAll(db, sql: """
                SELECT * FROM memory WHERE scope = ?
                  AND (? IS NULL OR workspace_root = ?)
                  AND \(Self.activeClause)
                ORDER BY id DESC LIMIT 400
                """, arguments: [scope, workspaceRoot, workspaceRoot])
            .map(Self.item(from:))
        }

        // Newest first: when several records say the same thing, the merge lands on the
        // most recent one, so `created_at` does not move backwards.
        return candidates.first { Self.contentTokens($0.content) == incomingContent }
    }

    private static let tokenRegex = try! NSRegularExpression(pattern: "[\\p{L}\\p{N}]+")

    static func tokenSet(_ text: String) -> Set<String> {
        let lower = text.lowercased()
        let range = NSRange(lower.startIndex..., in: lower)
        return Set(tokenRegex.matches(in: lower, range: range).compactMap { match in
            Range(match.range, in: lower).map { String(lower[$0]) }
        })
    }

    static func jaccard(_ a: Set<String>, _ b: Set<String>) -> Double {
        guard !a.isEmpty, !b.isEmpty else { return 0 }
        let intersection = a.intersection(b).count
        let union = a.count + b.count - intersection
        return union == 0 ? 0 : Double(intersection) / Double(union)
    }

    func item(id: Int64) throws -> MemoryItem? {
        try database.queue.read { db in
            try Row.fetchOne(db, sql: "SELECT * FROM memory WHERE id = ?", arguments: [id])
                .map(Self.item(from:))
        }
    }

    func delete(id: Int64) throws {
        try database.queue.write { db in
            guard let row = try Row.fetchOne(
                db, sql: "SELECT * FROM memory WHERE id = ?", arguments: [id]
            ) else { return }
            try db.execute(sql: """
                INSERT INTO memory_tombstones (content_hash, source_client_id, quote_hash,
                    scope, workspace_root, reason, created_at)
                VALUES (?, ?, ?, ?, ?, 'forget', ?)
                """, arguments: [
                    row["content_hash"], row["source_client_id"], row["quote_hash"],
                    row["scope"], row["workspace_root"], Timestamps.now()
                ])
            // R60: forgetting a replacement must not make the record it superseded
            // current again. The old row stays in history, archived.
            if let previous = row["supersedes_id"] as Int64? {
                try db.execute(sql: """
                    UPDATE memory SET archived = 1, trust = 'stale' WHERE id = ?
                    """, arguments: [previous])
            }
            try db.execute(sql: "DELETE FROM memory WHERE id = ?", arguments: [id])
            try db.execute(sql: "DELETE FROM memory_links WHERE from_id = ? OR to_id = ?",
                           arguments: [id, id])
            try db.execute(sql: "DELETE FROM memory_events WHERE memory_id = ?", arguments: [id])
            try db.execute(
                sql: "DELETE FROM embeddings WHERE ref_kind = 'memory' AND ref_id = ?",
                arguments: [String(id)]
            )
        }
    }

    private static func item(from row: Row) -> MemoryItem {
        let tagsJSON: String = row["tags"]
        let tags: [String]
        if let data = tagsJSON.data(using: .utf8) {
            tags = (try? JSONDecoder().decode([String].self, from: data)) ?? []
        } else {
            tags = []
        }

        return MemoryItem(
            id: row["id"],
            scope: row["scope"],
            content: row["content"],
            kind: row["kind"],
            tags: tags,
            createdAt: row["created_at"],
            pinned: (row["pinned"] as Int? ?? 0) != 0,
            hits: row["hits"] as Int? ?? 0,
            lastUsedAt: row["last_used_at"],
            area: row["area"] as String? ?? "fact",
            quote: row["quote"] as String?,
            supersedesID: row["supersedes_id"] as Int64?,
            mergedInto: row["merged_into"] as Int64?,
            archived: (row["archived"] as Int? ?? 0) != 0,
            workspaceRoot: row["workspace_root"] as String?,
            trust: row["trust"] as String? ?? "unverified",
            sourceClientID: row["source_client_id"] as String?,
            quoteStart: row["quote_start"] as Int?,
            quoteEnd: row["quote_end"] as Int?,
            quoteHash: row["quote_hash"] as String?,
            subject: row["subject"] as String?,
            acquisition: row["acquisition"] as String? ?? "legacy",
            meaningVerified: (row["meaning_verified"] as Int? ?? 0) != 0,
            localOnly: (row["local_only"] as Int? ?? 0) != 0,
            observedAt: row["observed_at"] as String?,
            validFrom: row["valid_from"] as String?,
            validTo: row["valid_to"] as String?,
            claimType: row["claim_type"] as String? ?? "fact",
            entityID: row["entity_id"] as Int64?,
            importance: row["importance"] as Int? ?? 1,
            updatedAt: row["updated_at"] as String? ?? ""
        )
    }
}
/// R34.2: one call that answers "is memory a tool or a dump".
struct MemoryStats: Equatable, Sendable {
    var byArea: [String: Int]
    var pinned: Int
    /// Saved as a result claim without a proving command (R33.1).
    var unverified: Int
    /// Records that contradict another record in the same area (R33.3).
    var contradictions: Int
    /// Will be collected by GC within 30 days if nothing touches them.
    var gcSoon: Int
    /// Never read since it was written.
    var neverUsed: Int
    var archived: Int = 0

    var total: Int { byArea.values.reduce(0, +) }
}
