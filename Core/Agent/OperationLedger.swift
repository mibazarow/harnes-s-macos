import CryptoKit
import Foundation
import GRDB

/// R30.5 / R67: an operation has explicit states, and `unknown` never expires on a
/// timer. It blocks the same operation until a person reconciles the actual outcome.
enum OperationState: String, Sendable {
    case prepared
    case running
    case succeeded
    case failed
    case unknown
    /// R67: rows written before stable identities existed. They cannot be correlated
    /// with a new claim, so they are marked instead of being treated as a guarantee.
    case legacy

    var blocksRepeat: Bool { self == .prepared || self == .running || self == .unknown }
}

/// Kept for callers and tests that describe an outcome: `done` is `succeeded`.
enum OperationOutcome: String, Sendable {
    case done, failed, unknown

    var state: OperationState {
        switch self {
        case .done: return .succeeded
        case .failed: return .failed
        case .unknown: return .unknown
        }
    }

    /// Appended to the tool output so the model reads the rule, not just a code.
    var line: String? {
        guard self == .unknown else { return nil }
        return "outcome: unknown — результат неизвестен. Не повторяй это действие; "
            + "проверь состояние (файл, процесс, сервис) и скажи пользователю, что проверить."
    }
}

enum OperationClaim: Sendable, Equatable {
    case allowed(Int64)
    case refused(String)
}

actor OperationLedger {
    /// R67: the old ten-minute window let a lost side effect be repeated by waiting.
    /// Unknown is now permanent until reconciliation; the constant stays for the
    /// message and for legacy compatibility.
    static let window: TimeInterval = 600
    static let hashVersion = 2

    private let database: AppDatabase

    init(database: AppDatabase) {
        self.database = database
    }

    /// Stable across processes: Swift's `Hasher` is seeded per process, which made the
    /// old key useless after a restart. SHA-256 over a versioned canonical string is the
    /// same in every process and on every launch.
    static func identity(
        tool: String,
        argsHash: String,
        workspace: String = "",
        target: String = ""
    ) -> String {
        let material = "v\(hashVersion)\u{1F}\(tool)\u{1F}\(workspace)\u{1F}"
            + "\(target)\u{1F}\(argsHash)"
        return SHA256.hash(data: Data(material.utf8))
            .map { String(format: "%02x", $0) }
            .joined()
    }

    /// Canonical JSON when possible: key order must not change the operation identity.
    static func canonicalArguments(_ args: [String: Any]) -> String {
        guard JSONSerialization.isValidJSONObject(args),
              let data = try? JSONSerialization.data(withJSONObject: args,
                                                     options: [.sortedKeys]),
              let text = String(data: data, encoding: .utf8)
        else { return String(describing: args) }
        return text
    }

    static func argsHash(_ parts: String...) -> String {
        let material = parts.joined(separator: "\u{1F}")
        return SHA256.hash(data: Data(material.utf8))
            .map { String(format: "%02x", $0) }
            .joined()
    }

    func claim(
        tool: String,
        argsHash: String,
        workspace: String = "",
        target: String = "",
        operationID: String = UUID().uuidString,
        now: Date = Date()
    ) throws -> OperationClaim {
        try database.queue.write { db in
            // The check and the insert share one transaction: two processes cannot both
            // see "free" and then both insert.
            if let row = try Row.fetchOne(db, sql: """
                SELECT id, state FROM operations
                WHERE tool = ? AND args_hash = ? AND hash_version = ?
                  AND state IN ('prepared', 'running', 'unknown')
                ORDER BY id DESC LIMIT 1
                """, arguments: [tool, argsHash, Self.hashVersion]) {
                let state: OperationState = OperationState(rawValue: row["state"]) ?? .unknown
                let id: Int64 = row["id"]
                if state == .unknown {
                    return .refused(
                        "Эта операция (\(tool)) уже отправлялась и осталась без ответа "
                        + "(operation #\(id), outcome: unknown). Повтор запрещён, пока исход "
                        + "не проверен: посмотри файл, процесс или сервис и закрой операцию "
                        + "через reconciliation."
                    )
                }
                return .refused(
                    "Операция \(tool) #\(id) ещё выполняется (\(state.rawValue)). "
                    + "Дождись результата или проверь процесс, а не запускай копию."
                )
            }

            try db.execute(sql: """
                INSERT INTO operations (tool, args_hash, claimed_at, outcome, state,
                    operation_id, workspace, target, hash_version)
                VALUES (?, ?, ?, 'prepared', 'prepared', ?, ?, ?, ?)
                """, arguments: [
                    tool, argsHash, now.ISO8601Format(), operationID, workspace, target,
                    Self.hashVersion
                ])
            return .allowed(db.lastInsertedRowID)
        }
    }

    /// After the prepared row exists, the side effect is about to happen.
    func markRunning(_ id: Int64) throws {
        try transition(id, from: [.prepared], to: .running, note: nil)
    }

    func finish(_ id: Int64, outcome: OperationOutcome, now: Date = Date()) throws {
        try transition(id, from: [.prepared, .running], to: outcome.state, note: nil,
                       now: now)
    }

    /// R67: a person checked the outside world. Reconciliation is the only way an
    /// `unknown` row stops blocking, and it records the evidence in `note`.
    func reconcile(_ id: Int64, state: OperationState, note: String?, now: Date = Date()) throws {
        guard state != .prepared && state != .running && state != .legacy else {
            throw ConfigurationError.invalidArguments(
                "reconciliation принимает только succeeded, failed или unknown."
            )
        }
        try transition(id, from: [.unknown, .prepared, .running, .succeeded, .failed],
                       to: state, note: note, now: now)
    }

    private func transition(
        _ id: Int64,
        from allowed: Set<OperationState>,
        to next: OperationState,
        note: String?,
        now: Date = Date()
    ) throws {
        try database.queue.write { db in
            guard let raw = try String.fetchOne(
                db, sql: "SELECT state FROM operations WHERE id = ?", arguments: [id]
            ), let current = OperationState(rawValue: raw) else {
                throw ConfigurationError.notFound("операция #\(id)")
            }
            guard allowed.contains(current) else {
                throw ConfigurationError.invalidArguments(
                    "Операция #\(id) в состоянии \(current.rawValue); "
                    + "переход в \(next.rawValue) не разрешён."
                )
            }
            try db.execute(sql: """
                UPDATE operations SET state = ?, outcome = ?, finished_at = ?,
                    note = COALESCE(?, note)
                WHERE id = ?
                """, arguments: [
                    next.rawValue, next.rawValue, now.ISO8601Format(), note, id
                ])
        }
    }

    /// R67: at launch, every prepared/running row lost its process. Its external effect
    /// is unknown, not "done"; the row blocks repetition until reconciled.
    @discardableResult
    func recoverInterrupted(now: Date = Date()) throws -> Int {
        try database.queue.write { db in
            try db.execute(sql: """
                UPDATE operations SET state = 'unknown', outcome = 'unknown',
                    finished_at = ?, note = COALESCE(note, 'прервано перезапуском')
                WHERE state IN ('prepared', 'running')
                """, arguments: [now.ISO8601Format()])
            return db.changesCount
        }
    }

    func pendingUnknown() throws -> [(id: Int64, tool: String, operationID: String?)] {
        try database.queue.read { db in
            try Row.fetchAll(db, sql: """
                SELECT id, tool, operation_id FROM operations
                WHERE state = 'unknown' ORDER BY id DESC
                """).map {
                (id: $0["id"] as Int64, tool: $0["tool"] as String,
                 operationID: $0["operation_id"] as String?)
            }
        }
    }

    func state(of id: Int64) throws -> OperationState? {
        try database.queue.read { db in
            try String.fetchOne(db, sql: "SELECT state FROM operations WHERE id = ?",
                                arguments: [id])
                .flatMap(OperationState.init(rawValue:))
        }
    }

    func outcome(
        tool: String, argsHash: String, within: TimeInterval = 600
    ) throws -> OperationOutcome? {
        // `within` is kept for source compatibility; unknown no longer expires.
        try database.queue.read { db in
            try String.fetchOne(db, sql: """
                SELECT state FROM operations
                WHERE tool = ? AND args_hash = ? AND hash_version = ?
                ORDER BY id DESC LIMIT 1
                """, arguments: [tool, argsHash, Self.hashVersion])
                .flatMap(OperationState.init(rawValue:))
                .flatMap { state in
                    switch state {
                    case .succeeded: return .done
                    case .failed: return .failed
                    case .unknown, .prepared, .running: return .unknown
                    case .legacy: return nil
                    }
                }
        }
    }

    func count() throws -> Int {
        try database.queue.read { db in
            try Int.fetchOne(db, sql: "SELECT COUNT(*) FROM operations") ?? 0
        }
    }
}
