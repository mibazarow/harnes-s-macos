import Foundation
import GRDB

/// R30.6: every step is auditable — what ran, over what, why it was allowed, what it cost.
/// Read-only calls are recorded too: a journal with only mutations cannot answer
/// "почему он это увидел".
actor ActionJournal {
    struct Entry: Sendable, Equatable {
        let id: Int64
        let sessionID: String
        let messageID: String
        let step: Int
        let at: String
        let tool: String
        let argsSummary: String
        let outcome: String
        let model: String
        let promptTokens: Int
        let completionTokens: Int
        let costUSD: Double
        let becauseKind: String
        let becauseQuote: String
        /// B8: the tool's own error text. Empty for a successful call.
        let error: String
        /// B10: "tool" or "model". A model call is not a tool.
        let kind: String
    }

    struct Draft: Sendable {
        let sessionID: String
        let messageID: String
        let step: Int
        let tool: String
        let args: String
        let outcome: String
        let model: String
        let promptTokens: Int
        let completionTokens: Int
        let costUSD: Double
        let becauseKind: String
        var becauseQuote: String
        /// B8: why the call failed, in the tool's own words.
        var error: String? = nil
        /// B10: "tool" by default; the model call passes "model".
        var kind: String = "tool"
    }

    static let retentionDays = 30
    static let maxArgsSummary = 200

    private let database: AppDatabase

    init(database: AppDatabase) {
        self.database = database
    }

    /// R53: keys whose values never belong in the journal. Compared lowercased.
    static let sensitiveKeys: Set<String> = [
        "value", "token", "password", "passwd", "secret", "api_key", "apikey", "api-key",
        "authorization", "cookie", "set-cookie", "x-api-key", "access_token",
        "refresh_token", "client_secret", "private_key", "session_token"
    ]

    /// Secrets never reach the journal. Structural fields are redacted by name; free
    /// text (shell commands, error bodies) gets a conservative pattern pass. This is a
    /// contract for known fields and test canaries, not a promise to find every secret
    /// in arbitrary prose.
    static func summary(_ args: String) -> String {
        summary(tool: "", args: args)
    }

    static func summary(tool: String, args: String) -> String {
        let structured = redactJSON(sanitizedArguments(tool: tool, args: args), tool: tool)
        var text = redactFreeText(structured)
        if tool == "secret_save" { text = redactSecretValue(text) }
        text = text.replacingOccurrences(of: "\n", with: " ")
        return String(text.prefix(Self.maxArgsSummary))
    }

    /// F8: typed/assigned/clipboard text never reaches the journal as characters. The
    /// call keeps its shape, but `text`/`value` becomes `textLength: N`.
    static func sanitizedArguments(tool: String, args: String) -> String {
        guard let data = args.data(using: .utf8),
              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { return args }
        var copy = object
        let action = (copy["action"] as? String)?.lowercased() ?? ""
        var changed = false

        func replace(_ key: String) {
            if let text = copy[key] as? String {
                copy.removeValue(forKey: key)
                copy["textLength"] = text.count
                changed = true
            }
        }

        switch tool {
        case "keyboard":
            if action == "type" || copy["text"] != nil { replace("text") }
        case "ui":
            if ["type", "set_value", "press"].contains(action) {
                replace("text")
                replace("value")
            }
        case "clipboard":
            if action == "write" || copy["text"] != nil { replace("text") }
        default:
            break
        }
        guard changed,
              let encoded = try? JSONSerialization.data(withJSONObject: copy, options: [.sortedKeys]),
              let string = String(data: encoded, encoding: .utf8) else { return args }
        return string
    }

    /// Error bodies and quotes can repeat a secret even when the arguments were clean.
    static func scrub(_ text: String, tool: String? = nil, limit: Int = 500) -> String {
        var value = redactFreeText(text)
        if tool == "secret_save" { value = redactSecretValue(value) }
        return String(value.prefix(limit))
    }

    /// `{"value":"..."}` has no sensitive key name of its own: it is sensitive because
    /// of the tool that sent it. Legacy/truncated JSON still gets this pass.
    private static func redactSecretValue(_ text: String) -> String {
        text.replacingOccurrences(
            of: #"(?i)(["']?value["']?\s*[:=]\s*["']?)[^"',}\s]+"#,
            with: "$1<redacted>", options: .regularExpression
        )
    }

    private static func redactJSON(_ text: String, tool: String) -> String {
        guard let data = text.data(using: .utf8),
              let object = try? JSONSerialization.jsonObject(with: data),
              JSONSerialization.isValidJSONObject(object),
              let redacted = redactJSONObject(object, tool: tool),
              let encoded = try? JSONSerialization.data(withJSONObject: redacted,
                                                        options: [.sortedKeys]),
              let string = String(data: encoded, encoding: .utf8)
        else { return text }
        return string
    }

    private static func redactJSONObject(_ object: Any, tool: String) -> Any? {
        if let dictionary = object as? [String: Any] {
            var result: [String: Any] = [:]
            for (key, value) in dictionary {
                let lower = key.lowercased()
                let isSecret = sensitiveKeys.contains(lower)
                    || (tool == "secret_save" && lower == "value")
                if isSecret {
                    result[key] = "<redacted>"
                } else if let nested = redactJSONObject(value, tool: tool) {
                    result[key] = nested
                } else {
                    result[key] = value
                }
            }
            return result
        }
        if let array = object as? [Any] {
            return array.map { redactJSONObject($0, tool: tool) ?? $0 }
        }
        return object
    }

    static func redactFreeText(_ text: String) -> String {
        var value = text
        let rules: [(String, String)] = [
            (#"(?i)(authorization|cookie|set-cookie|x-api-key)\s*[:=]\s*[^\n,}]+"#,
             "$1=<redacted>"),
            (#"(?i)(api[_-]?key|access_token|refresh_token|client_secret|private_key|password|passwd|secret|token)\s*["']?\s*[:=]\s*["']?[^"',}\s]+"#,
             "$1=<redacted>"),
            (#"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{8,}"#, "Bearer <redacted>"),
            (#"\bsk-[A-Za-z0-9_-]{8,}"#, "<redacted>"),
            (#"\b[A-Fa-f0-9]{32,}\b"#, "<redacted>"),
            (#"(?i)\b(password|passwd|token|secret|api[_-]?key|пароль|токен|секрет)\b\s*[:=]?\s+[^\s,;]+"#,
             "$1 <redacted>"),
            (#"(?i)(--password[= ]|--token[= ])\S+"#, "$1<redacted>"),
            (#"(?i)\b([A-Z0-9_]*(?:PASSWORD|TOKEN|SECRET|API_KEY)[A-Z0-9_]*)=\S+"#,
             "$1=<redacted>"),
            (#"://[^/\s:@]+:[^/\s@]+@"#, "://<redacted>@")
        ]
        for (pattern, replacement) in rules {
            value = value.replacingOccurrences(
                of: pattern, with: replacement, options: .regularExpression
            )
        }
        return value
    }

    func record(_ draft: Draft, now: Date = Date()) throws -> Int64 {
        try database.queue.write { db in
            try db.execute(sql: """
                INSERT INTO actions (session_id, message_id, step, at, tool, args_summary,
                    outcome, model, prompt_tokens, completion_tokens, cost_usd,
                    because_kind, because_quote, error, kind)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """, arguments: [
                    draft.sessionID, draft.messageID, draft.step, now.ISO8601Format(),
                    draft.tool, Self.summary(tool: draft.tool, args: draft.args),
                    draft.outcome, draft.model,
                    draft.promptTokens, draft.completionTokens, draft.costUSD,
                    draft.becauseKind, Self.scrub(draft.becauseQuote, limit: 300),
                    draft.error.map { Self.scrub($0) }, draft.kind
                ])
            return db.lastInsertedRowID
        }
    }

    func list(limit: Int = 50) throws -> [Entry] {
        try database.queue.read { db in
            try Row.fetchAll(db, sql: """
                SELECT * FROM actions ORDER BY id DESC LIMIT ?
                """, arguments: [limit]).map(Self.entry(from:))
        }
    }

    func show(_ id: Int64) throws -> Entry? {
        try database.queue.read { db in
            try Row.fetchOne(db, sql: "SELECT * FROM actions WHERE id = ?", arguments: [id])
                .map(Self.entry(from:))
        }
    }

    func count() throws -> Int {
        try database.queue.read { db in
            try Int.fetchOne(db, sql: "SELECT COUNT(*) FROM actions") ?? 0
        }
    }

    /// B10: tool usage without the model calls mixed in. `tool = 'model'` used to be the
    /// top "tool" in every count.
    func toolUsage(since: Date) throws -> [(tool: String, count: Int)] {
        try database.queue.read { db in
            try Row.fetchAll(db, sql: """
                SELECT tool, COUNT(*) AS c FROM actions
                WHERE kind = 'tool' AND at >= ?
                GROUP BY tool ORDER BY c DESC
                """, arguments: [since.ISO8601Format()])
            .map { (tool: $0["tool"] as String, count: $0["c"] as Int) }
        }
    }

    /// R35.2: how many times one tool ran since a moment, for the weekly memory report.
    func count(tool: String, since: Date) throws -> Int {
        try database.queue.read { db in
            try Int.fetchOne(db, sql: """
                SELECT COUNT(*) FROM actions WHERE tool = ? AND at >= ?
                """, arguments: [tool, since.ISO8601Format()]) ?? 0
        }
    }

    /// CSV in `artifacts/`, one row per action. The header is fixed so a spreadsheet can
    /// be built from it without guessing.
    func export(from: Date, to: Date) throws -> URL {
        let rows = try database.queue.read { db in
            try Row.fetchAll(db, sql: """
                SELECT * FROM actions WHERE at >= ? AND at <= ? ORDER BY id ASC
                """, arguments: [from.ISO8601Format(), to.ISO8601Format()])
                .map(Self.entry(from:))
        }
        // Legacy rows were written before structural redaction, so scrub every field
        // again on export instead of trusting the stored copy.
        var csv = "id,session,message,step,at,tool,args,outcome,model,prompt_tokens,"
            + "completion_tokens,cost_usd,because_kind,because_quote,kind,error,csv_version\n"
        for row in rows {
            let fields = [
                String(row.id), row.sessionID, row.messageID, String(row.step), row.at,
                row.tool, Self.summary(tool: row.tool, args: row.argsSummary),
                row.outcome, row.model,
                String(row.promptTokens), String(row.completionTokens),
                String(format: "%.6f", row.costUSD), row.becauseKind,
                Self.scrub(row.becauseQuote, limit: 300),
                row.kind, Self.scrub(row.error), "2"
            ]
            csv += fields.map(Self.csvField).joined(separator: ",") + "\n"
        }
        try AppPaths.ensureDirectory(AppPaths.artifactsDirectory)
        let url = AppPaths.artifactsDirectory
            .appendingPathComponent("actions-\(Int(Date().timeIntervalSince1970)).csv")
        try csv.write(to: url, atomically: true, encoding: .utf8)
        return url
    }

    /// R53: preview before an export leaves the app. The warning is deliberate: rows
    /// written before structural redaction can still contain a secret, and a preview is
    /// the last point where the user can notice it.
    func preview(from: Date, to: Date, limit: Int = 15) throws -> String {
        let rows = try database.queue.read { db in
            try Row.fetchAll(db, sql: """
                SELECT * FROM actions WHERE at >= ? AND at <= ? ORDER BY id ASC LIMIT ?
                """, arguments: [from.ISO8601Format(), to.ISO8601Format(), limit])
                .map(Self.entry(from:))
        }
        var text = "Предпросмотр CSV (первые \(min(limit, rows.count)) строк). "
            + "Старые журналы могли быть записаны до очистки: проверь данные перед отправкой.\n"
            + "id,tool,args,because_quote,kind,error\n"
        for row in rows {
            let fields = [
                String(row.id), row.tool,
                Self.summary(tool: row.tool, args: row.argsSummary),
                Self.scrub(row.becauseQuote, limit: 300),
                row.kind, Self.scrub(row.error), "2"
            ]
            text += fields.map(Self.csvField).joined(separator: ",") + "\n"
        }
        return text
    }

    /// R53: explicit, confirmed cleanup of rows written before structural redaction.
    /// It never restores a value and never touches ordinary fields.
    @discardableResult
    func scrubStoredSecrets(now: Date = Date()) throws -> Int {
        let rows = try database.queue.read { db in
            try Row.fetchAll(db, sql: "SELECT * FROM actions ORDER BY id")
                .map(Self.entry(from:))
        }
        var changed = 0
        for row in rows {
            let args = Self.summary(tool: row.tool, args: row.argsSummary)
            let quote = Self.scrub(row.becauseQuote, limit: 300)
            let error = Self.scrub(row.error)
            guard args != row.argsSummary || quote != row.becauseQuote || error != row.error
            else { continue }
            try database.queue.write { db in
                try db.execute(sql: """
                    UPDATE actions SET args_summary = ?, because_quote = ?, error = ?
                    WHERE id = ?
                    """, arguments: [args, quote, error, row.id])
            }
            changed += 1
        }
        return changed
    }

    /// Older than the retention window leaves the database; the CSV is the archive.
    @discardableResult
    func prune(now: Date = Date()) throws -> Int {
        let cutoff = now.addingTimeInterval(-Double(Self.retentionDays) * 86_400).ISO8601Format()
        return try database.queue.write { db in
            try db.execute(sql: "DELETE FROM actions WHERE at < ?", arguments: [cutoff])
            return db.changesCount
        }
    }

    /// Retention with an archive: old rows go to CSV first, then leave the database.
    func archiveAndPrune(now: Date = Date()) throws -> (exported: URL?, removed: Int) {
        let cutoff = now.addingTimeInterval(-Double(Self.retentionDays) * 86_400)
        let old = try database.queue.read { db in
            try Int.fetchOne(db, sql: "SELECT COUNT(*) FROM actions WHERE at < ?",
                             arguments: [cutoff.ISO8601Format()]) ?? 0
        }
        guard old > 0 else { return (nil, 0) }
        let url = try export(from: Date.distantPast, to: cutoff)
        let removed = try prune(now: now)
        return (url, removed)
    }

    private static func csvField(_ value: String) -> String {
        // R56: a cell that starts with =, +, -, @ or a control prefix is executed as a
        // formula by spreadsheet apps. A leading apostrophe keeps the text visible and
        // stops execution.
        var text = value
        if let first = text.first,
           ["=", "+", "-", "@", "\t", "\r"].contains(String(first)) {
            text = "'" + text
        }
        guard text.contains(",") || text.contains("\"") || text.contains("\n") else {
            return text
        }
        return "\"" + text.replacingOccurrences(of: "\"", with: "\"\"") + "\""
    }

    private static func entry(from row: Row) -> Entry {
        Entry(
            id: row["id"], sessionID: row["session_id"], messageID: row["message_id"],
            step: row["step"], at: row["at"], tool: row["tool"],
            argsSummary: row["args_summary"], outcome: row["outcome"], model: row["model"],
            promptTokens: row["prompt_tokens"], completionTokens: row["completion_tokens"],
            costUSD: row["cost_usd"], becauseKind: row["because_kind"],
            becauseQuote: row["because_quote"], error: row["error"] as String? ?? "",
            kind: row["kind"] as String? ?? "tool"
        )
    }
}
