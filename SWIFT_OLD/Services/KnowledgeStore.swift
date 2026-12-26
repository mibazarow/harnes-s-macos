import Foundation
import GRDB

/// R72: saved observations, grouped by source, with revisions preserved. It never
/// authorizes an action and never becomes a user-memory rule.
actor KnowledgeStore {
    private let database: AppDatabase

    init(database: AppDatabase) {
        self.database = database
    }

    @discardableResult
    func save(
        query: String?, kind: KnowledgeObservation.Kind, statement: String,
        url: String, finalURL: String?, title: String?, publishedAt: String?,
        quote: String?, textHash: String, scope: String, workspaceRoot: String?,
        now: Date = Date()
    ) throws -> KnowledgeObservation {
        let duplicate = try database.queue.read { db in
            try Row.fetchOne(db, sql: """
                SELECT * FROM knowledge_observations WHERE url = ? AND text_hash = ?
                ORDER BY created_at DESC LIMIT 1
                """, arguments: [url, textHash]).map(Self.decode)
        }
        if let duplicate { return duplicate }

        let previous = try database.queue.read { db in
            try String.fetchOne(db, sql: """
                SELECT id FROM knowledge_observations WHERE url = ?
                ORDER BY created_at DESC LIMIT 1
                """, arguments: [url])
        }
        let observation = KnowledgeObservation(
            id: UUID().uuidString, query: query, kind: kind, statement: statement,
            url: url, finalURL: finalURL, title: title,
            retrievedAt: now.ISO8601Format(), publishedAt: publishedAt,
            quote: quote, textHash: textHash, scope: scope, workspaceRoot: workspaceRoot,
            ttlSeconds: Int(kind.ttl), revisionOf: previous
        )
        try database.queue.write { db in
            try db.execute(sql: """
                INSERT INTO knowledge_observations (id, query, kind, statement, url,
                    final_url, title, retrieved_at, published_at, quote, text_hash,
                    scope, workspace_root, ttl_seconds, revision_of, created_at)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """, arguments: [
                    observation.id, query, kind.rawValue, statement, url, finalURL, title,
                    observation.retrievedAt, publishedAt, quote, textHash, scope,
                    workspaceRoot, observation.ttlSeconds, previous, observation.retrievedAt
                ])
        }
        return observation
    }

    func lookup(query: String? = nil, kind: KnowledgeObservation.Kind? = nil,
                url: String? = nil, limit: Int = 10) throws -> [KnowledgeObservation] {
        return try database.queue.read { db in
            var clauses: [String] = ["1=1"]
            var args: [DatabaseValueConvertible?] = []
            if let kind { clauses.append("kind = ?"); args.append(kind.rawValue) }
            if let url { clauses.append("url = ?"); args.append(url) }
            let rows = try Row.fetchAll(db, sql: """
                SELECT * FROM knowledge_observations
                WHERE \(clauses.joined(separator: " AND "))
                ORDER BY retrieved_at DESC LIMIT 200
                """, arguments: StatementArguments(args))
            var items = rows.map(Self.decode)
            // SQLite's lower() is ASCII-only, so Cyrillic search is done in Swift.
            if let query, !query.isEmpty {
                items = items.filter {
                    $0.statement.localizedCaseInsensitiveContains(query)
                        || ($0.title?.localizedCaseInsensitiveContains(query) ?? false)
                        || $0.url.localizedCaseInsensitiveContains(query)
                }
            }
            return Array(items.prefix(limit))
        }
    }

    func byID(_ id: String) throws -> KnowledgeObservation? {
        try database.queue.read { db in
            try Row.fetchOne(db, sql: "SELECT * FROM knowledge_observations WHERE id = ?",
                             arguments: [id]).map(Self.decode)
        }
    }

    static func decode(_ row: Row) -> KnowledgeObservation {
        KnowledgeObservation(
            id: row["id"], query: row["query"],
            kind: KnowledgeObservation.Kind(rawValue: row["kind"]) ?? .general,
            statement: row["statement"], url: row["url"], finalURL: row["final_url"],
            title: row["title"], retrievedAt: row["retrieved_at"],
            publishedAt: row["published_at"], quote: row["quote"],
            textHash: row["text_hash"], scope: row["scope"],
            workspaceRoot: row["workspace_root"], ttlSeconds: row["ttl_seconds"],
            revisionOf: row["revision_of"]
        )
    }
}
