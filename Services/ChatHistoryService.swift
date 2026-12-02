import Foundation
import GRDB

struct StoredMessage: Sendable {
    let id: Int64
    let clientID: String?
    let role: String
    let text: String
    let reasoning: String?
    let exchanges: [ToolExchange]
    let tools: [ToolTrace]
    let createdAt: String
    /// R78: complete, streaming, cancelled. Legacy rows read as complete.
    let status: String
    /// Logical order assigned before the asynchronous write; nil for legacy rows.
    let sequence: Int64?
    /// R63: the project this conversation happened in; nil for legacy rows.
    let projectID: String?
    let receipt: MemoryReceipt?
}

actor ChatHistoryService {
    private let database: AppDatabase

    init(database: AppDatabase) {
        self.database = database
    }

    struct Draft: Sendable {
        var clientID: String
        var runID: String?
        var role: ChatMessage.Role
        var text: String
        var reasoning: String?
        var exchanges: [ToolExchange]
        var tools: [ToolTrace]
        var status: String
        var sequence: Int64?
        var projectID: String?
        var receipt: MemoryReceipt?

        init(
            clientID: String = UUID().uuidString,
            runID: String? = nil,
            role: ChatMessage.Role,
            text: String,
            reasoning: String?,
            exchanges: [ToolExchange] = [],
            tools: [ToolTrace] = [],
            status: String = "complete",
            sequence: Int64? = nil,
            projectID: String? = nil,
            receipt: MemoryReceipt? = nil
        ) {
            self.clientID = clientID
            self.runID = runID
            self.role = role
            self.text = text
            self.reasoning = reasoning
            self.exchanges = exchanges
            self.tools = tools
            self.status = status
            self.sequence = sequence
            self.projectID = projectID
            self.receipt = receipt
        }
    }

    /// R78: one idempotent write per client UUID. A checkpoint and the final answer are
    /// the same row, so a retry cannot create a duplicate and a delayed write cannot
    /// reorder the transcript.
    @discardableResult
    func upsert(_ draft: Draft) throws -> Int64 {
        let trimmed = draft.text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty || draft.reasoning != nil
                || !draft.exchanges.isEmpty || !draft.tools.isEmpty else {
            throw ConfigurationError.invalidArguments("Пустую строку истории не пишем.")
        }
        let exchanges = Self.encodeExchanges(draft.exchanges)
        let tools = Self.encodeTools(draft.tools)
        let receipt = draft.receipt.flatMap {
            try? JSONEncoder().encode($0)
        }.flatMap { String(data: $0, encoding: .utf8) }
        let now = Timestamps.now()
        return try database.queue.write { db in
            if let existing = try Int64.fetchOne(
                db, sql: "SELECT id FROM messages WHERE client_id = ?",
                arguments: [draft.clientID]
            ) {
                try db.execute(sql: """
                    UPDATE messages SET text = ?, reasoning = ?, exchanges = ?, tools = ?,
                        status = ?, updated_at = ?, memory_receipt = COALESCE(?, memory_receipt)
                    WHERE id = ?
                    """, arguments: [
                        draft.text, draft.reasoning, exchanges, tools, draft.status,
                        now, receipt, existing
                    ])
                return existing
            }
            let sequence = try draft.sequence ?? (Int64.fetchOne(
                db, sql: "SELECT COALESCE(MAX(sequence), 0) + 1 FROM messages"
            ) ?? 1)
            try db.execute(sql: """
                INSERT INTO messages (client_id, run_id, role, text, reasoning, exchanges,
                    tools, created_at, status, sequence, updated_at, project_id,
                    memory_receipt)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """, arguments: [
                    draft.clientID, draft.runID, draft.role.rawValue, draft.text,
                    draft.reasoning, exchanges, tools, now, draft.status, sequence, now,
                    draft.projectID, receipt
                ])
            return db.lastInsertedRowID
        }
    }

    /// Backwards-compatible convenience for callers with no client identity.
    @discardableResult
    func append(
        role: ChatMessage.Role,
        text: String,
        reasoning: String?,
        exchanges: [ToolExchange] = [],
        tools: [ToolTrace] = []
    ) throws -> Int64 {
        try upsert(Draft(
            role: role, text: text, reasoning: reasoning,
            exchanges: exchanges, tools: tools
        ))
    }

    /// One row shape for both directions. Decoding keeps the last two fields optional
    /// because rows written before they existed are still in the table; encoding always
    /// fills them, so the bytes on disk are unchanged.
    private struct ExchangeRow: Codable {
        let callID: String
        let name: String
        let arguments: String
        let output: String
        let isError: Bool
        let originalLength: Int?
        let isTrivial: Bool?
    }

    static func encodeExchanges(_ exchanges: [ToolExchange]) -> String? {
        guard !exchanges.isEmpty else { return nil }
        let rows = exchanges.map {
            ExchangeRow(
                callID: $0.callID,
                name: $0.name,
                arguments: $0.arguments,
                output: $0.output,
                isError: $0.isError,
                originalLength: $0.originalLength,
                isTrivial: $0.isTrivial
            )
        }
        guard let data = try? JSONEncoder().encode(rows) else { return nil }
        return String(data: data, encoding: .utf8)
    }

    static func decodeExchanges(_ raw: String?) -> [ToolExchange] {
        guard let raw, let data = raw.data(using: .utf8) else { return [] }
        guard let rows = try? JSONDecoder().decode([ExchangeRow].self, from: data) else { return [] }
        return rows.map {
            ToolExchange(
                callID: $0.callID,
                name: $0.name,
                arguments: $0.arguments,
                output: $0.output,
                isError: $0.isError,
                originalLength: $0.originalLength,
                isTrivial: $0.isTrivial
            )
        }
    }

    /// Trace rows written before `tools` existed decode with empty strings, so an old
    /// row is still readable instead of failing the whole transcript.
    private struct TraceRow: Codable {
        let name: String
        let summary: String
        let isError: Bool
        let imagePath: String?
        let callID: String?
        let arguments: String?
        let originalLength: Int?
        /// Optional on purpose: rows written before the field existed decode as `nil`.
        let duration: Double?
    }

    static func encodeTools(_ tools: [ToolTrace]) -> String? {
        guard !tools.isEmpty else { return nil }
        let rows = tools.map {
            TraceRow(
                name: $0.name,
                summary: $0.summary,
                isError: $0.isError,
                imagePath: $0.imagePath,
                callID: $0.callID,
                arguments: $0.arguments,
                originalLength: $0.originalLength,
                duration: $0.duration
            )
        }
        guard let data = try? JSONEncoder().encode(rows) else { return nil }
        return String(data: data, encoding: .utf8)
    }

    static func decodeReceipt(_ raw: String?) -> MemoryReceipt? {
        guard let raw, let data = raw.data(using: .utf8) else { return nil }
        return try? JSONDecoder().decode(MemoryReceipt.self, from: data)
    }

    static func decodeTools(_ raw: String?) -> [ToolTrace] {
        guard let raw, let data = raw.data(using: .utf8) else { return [] }
        guard let rows = try? JSONDecoder().decode([TraceRow].self, from: data) else { return [] }
        return rows.map {
            ToolTrace(
                name: $0.name,
                summary: $0.summary,
                isError: $0.isError,
                isRunning: false,
                imagePath: $0.imagePath,
                callID: $0.callID ?? "",
                arguments: $0.arguments ?? "",
                originalLength: $0.originalLength,
                duration: $0.duration
            )
        }
    }

    func recent(limit: Int = 200) throws -> [StoredMessage] {        try page(before: nil, limit: limit)
    }

    /// A page older than `id`, oldest last. Used for scroll-up pagination.
    /// R59: retry needs the original text by its stable client id.
    func message(clientID: String) throws -> StoredMessage? {
        try database.queue.read { db in
            try Row.fetchOne(db, sql: """
                SELECT id, client_id, role, text, reasoning, exchanges, tools, created_at,
                    status, sequence, project_id, memory_receipt
                FROM messages WHERE client_id = ?
                """, arguments: [clientID]).map {
                StoredMessage(
                    id: $0["id"],
                    clientID: $0["client_id"],
                    role: $0["role"],
                    text: $0["text"],
                    reasoning: $0["reasoning"],
                    exchanges: Self.decodeExchanges($0["exchanges"]),
                    tools: Self.decodeTools($0["tools"]),
                    createdAt: $0["created_at"],
                    status: $0["status"] ?? "complete",
                    sequence: $0["sequence"],
                    projectID: $0["project_id"],
                    receipt: Self.decodeReceipt($0["memory_receipt"])
                )
            }
        }
    }

    struct HistoryHit: Sendable {
        let message: StoredMessage
        let snippet: String
        let before: [StoredMessage]
        let after: [StoredMessage]
    }

    struct HistorySearchResult: Sendable {
        let hits: [HistoryHit]
        /// R63: the FTS index does not match the stored transcript. Shown explicitly
        /// instead of pretending the history is complete.
        let indexIncomplete: Bool
    }

    /// R63: read-only search over the full persisted history. The current screen is a
    /// different thing (TranscriptSearch); this one survives compaction and restarts.
    func searchHistory(
        query: String, from: Date? = nil, to: Date? = nil, role: String? = nil,
        projectID: String? = nil, limit: Int = 20
    ) throws -> HistorySearchResult {
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        let hits = try database.queue.read { db -> [HistoryHit] in
            var filters: [String] = ["1=1"]
            var args: [DatabaseValueConvertible?] = []
            if !trimmed.isEmpty {
                let tokens = trimmed.lowercased().split { !$0.isLetter && !$0.isNumber }
                    .map(String.init)
                let match = tokens.map { "\"\($0)\"*" }.joined(separator: " OR ")
                filters.append("messages_fts MATCH ?")
                args.append(match)
            }
            if let from {
                filters.append("m.created_at >= ?")
                args.append(from.ISO8601Format())
            }
            if let to {
                filters.append("m.created_at <= ?")
                args.append(to.ISO8601Format())
            }
            if let role {
                filters.append("m.role = ?")
                args.append(role)
            }
            if let projectID {
                filters.append("m.project_id = ?")
                args.append(projectID)
            }
            let sql: String
            if trimmed.isEmpty {
                sql = """
                    SELECT m.*, '' AS snippet FROM messages m
                    WHERE \(filters.joined(separator: " AND "))
                    ORDER BY m.id DESC LIMIT \(limit)
                    """
            } else {
                sql = """
                    SELECT m.*, snippet(messages_fts, 0, '«', '»', '…', 14) AS snippet
                    FROM messages_fts JOIN messages m ON m.id = messages_fts.rowid
                    WHERE \(filters.joined(separator: " AND "))
                    ORDER BY rank LIMIT \(limit)
                    """
            }
            let rows = try Row.fetchAll(db, sql: sql, arguments: StatementArguments(args))
            return try rows.map { row in
                let message = Self.decode(row)
                let before = try Self.neighbours(
                    db, id: message.id, direction: "before", limit: 2
                )
                let after = try Self.neighbours(
                    db, id: message.id, direction: "after", limit: 2
                )
                return HistoryHit(
                    message: message, snippet: row["snippet"] ?? "",
                    before: before, after: after
                )
            }
        }
        var indexIncomplete = false
        if hits.isEmpty {
            // Cheap enough when a search found nothing: answer "the index is broken"
            // instead of "the history has no such discussion".
            do {
                try database.queue.write { db in
                    try db.execute(sql: """
                        INSERT INTO messages_fts(messages_fts) VALUES('integrity-check')
                        """)
                }
            } catch {
                indexIncomplete = true
            }
        }
        return HistorySearchResult(hits: hits, indexIncomplete: indexIncomplete)
    }

    private static func neighbours(
        _ db: Database, id: Int64, direction: String, limit: Int
    ) throws -> [StoredMessage] {
        let predicate = direction == "before" ? "id < ?" : "id > ?"
        let order = direction == "before" ? "DESC" : "ASC"
        let rows = try Row.fetchAll(db, sql: """
            SELECT id, client_id, role, text, reasoning, exchanges, tools, created_at,
                status, sequence, project_id
            FROM messages WHERE \(predicate) ORDER BY id \(order) LIMIT \(limit)
            """, arguments: [id])
        let decoded = rows.map(Self.decode)
        return direction == "before" ? decoded.reversed() : decoded
    }

    private static func decode(_ row: Row) -> StoredMessage {
        StoredMessage(
            id: row["id"], clientID: row["client_id"], role: row["role"],
            text: row["text"], reasoning: row["reasoning"],
            exchanges: decodeExchanges(row["exchanges"]), tools: decodeTools(row["tools"]),
            createdAt: row["created_at"], status: row["status"] ?? "complete",
            sequence: row["sequence"], projectID: row["project_id"],
            receipt: decodeReceipt(row["memory_receipt"])
        )
    }

    func older(than id: Int64, limit: Int = 200) throws -> [StoredMessage] {
        try page(before: id, limit: limit)
    }

    func hasOlder(than id: Int64) throws -> Bool {
        try database.queue.read { db in
            try Int.fetchOne(
                db,
                sql: "SELECT 1 FROM messages WHERE id < ? LIMIT 1",
                arguments: [id]
            ) != nil
        }
    }

    private func page(before id: Int64?, limit: Int) throws -> [StoredMessage] {
        try database.queue.read { db in
            let rows: [Row]
            if let id {
                rows = try Row.fetchAll(db, sql: """
                    SELECT id, client_id, role, text, reasoning, exchanges, tools,
                        created_at, status, sequence, project_id, memory_receipt
                    FROM messages
                    WHERE id < ?
                    ORDER BY sequence IS NULL ASC, sequence DESC, id DESC
                    LIMIT ?
                    """, arguments: [id, limit])
            } else {
                rows = try Row.fetchAll(db, sql: """
                    SELECT id, client_id, role, text, reasoning, exchanges, tools,
                        created_at, status, sequence, project_id, memory_receipt
                    FROM messages
                    ORDER BY sequence IS NULL ASC, sequence DESC, id DESC
                    LIMIT ?
                    """, arguments: [limit])
            }
            return rows.map {
                StoredMessage(
                    id: $0["id"],
                    clientID: $0["client_id"],
                    role: $0["role"],
                    text: $0["text"],
                    reasoning: $0["reasoning"],
                    exchanges: Self.decodeExchanges($0["exchanges"]),
                    tools: Self.decodeTools($0["tools"]),
                    createdAt: $0["created_at"],
                    status: $0["status"] ?? "complete",
                    sequence: $0["sequence"],
                    projectID: $0["project_id"],
                    receipt: Self.decodeReceipt($0["memory_receipt"])
                )
            }
            .reversed()
        }
    }

    func count() throws -> Int {
        try database.queue.read { db in
            try Int.fetchOne(db, sql: "SELECT COUNT(*) FROM messages") ?? 0
        }
    }
}
