import CryptoKit
import Foundation
import GRDB

/// R69: a permission is a row created by a direct user decision, never by the model's
/// `confirm` argument. It names the task, the action, the target and (optionally) the
/// exact arguments, and it is single-use unless a scope says otherwise.
struct ApprovalGrant: Sendable, Equatable {
    let approvalID: String
    let taskID: String?
    let tool: String
    let action: String?
    let target: String?
    let workspace: String?
    let expiresAt: Date
}

actor GrantStore {
    private let database: AppDatabase

    init(database: AppDatabase) {
        self.database = database
    }

    static func argsFingerprint(_ args: [String: Any]) -> String {
        let canonical = TrustCheckSession.cacheKey(tool: "", args: args)
        return SHA256.hash(data: Data(canonical.utf8))
            .map { String(format: "%02x", $0) }.joined()
    }

    /// Called by the confirmation UI/handler after the person says yes.
    @discardableResult
    func issue(
        taskID: String?,
        tool: String,
        action: String?,
        target: String?,
        workspace: String?,
        argsFingerprint: String? = nil,
        ttl: TimeInterval = 300,
        source: String = "user",
        now: Date = Date()
    ) throws -> ApprovalGrant {
        let approvalID = UUID().uuidString
        let expires = now.addingTimeInterval(max(5, ttl))
        let fingerprint = argsFingerprint
        try database.queue.write { db in
            try db.execute(sql: """
                INSERT INTO grants (approval_id, task_id, tool, action, target, workspace,
                    args_hash, source, created_at, expires_at)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """, arguments: [
                    approvalID, taskID, tool, action, target, workspace, fingerprint,
                    source, now.ISO8601Format(), expires.ISO8601Format()
                ])
        }
        return ApprovalGrant(
            approvalID: approvalID, taskID: taskID, tool: tool, action: action,
            target: target, workspace: workspace, expiresAt: expires
        )
    }

    /// Consumes one matching grant and returns its approval id. The match includes the
    /// exact arguments when the grant pinned them; changing a target or a command
    /// therefore needs a new decision.
    func consume(
        taskID: String?,
        tool: String,
        action: String?,
        target: String?,
        workspace: String?,
        argsFingerprint: String,
        now: Date = Date()
    ) throws -> String? {
        let fingerprint = argsFingerprint
        return try database.queue.write { db in
            guard let row = try Row.fetchOne(db, sql: """
                SELECT id, approval_id, args_hash FROM grants
                WHERE revoked_at IS NULL AND used_at IS NULL
                  AND expires_at > ?
                  AND tool = ?
                  AND (action IS NULL OR action = ?)
                  AND (target IS NULL OR target = ?)
                  AND (workspace IS NULL OR workspace = ?)
                  AND (task_id IS NULL OR task_id = ?)
                  AND (args_hash IS NULL OR args_hash = ?)
                ORDER BY id ASC LIMIT 1
                """, arguments: [
                    now.ISO8601Format(), tool, action, target, workspace, taskID, fingerprint
                ]) else { return nil }

            let id: Int64 = row["id"]
            try db.execute(sql: "UPDATE grants SET used_at = ? WHERE id = ?",
                           arguments: [now.ISO8601Format(), id])
            return row["approval_id"]
        }
    }

    func revoke(taskID: String? = nil, now: Date = Date()) throws {
        try database.queue.write { db in
            if let taskID {
                try db.execute(sql: """
                    UPDATE grants SET revoked_at = ? WHERE task_id = ? AND revoked_at IS NULL
                    """, arguments: [now.ISO8601Format(), taskID])
            } else {
                try db.execute(sql: "UPDATE grants SET revoked_at = ? WHERE revoked_at IS NULL",
                               arguments: [now.ISO8601Format()])
            }
        }
    }

    func active(taskID: String? = nil, now: Date = Date()) throws -> [ApprovalGrant] {
        try database.queue.read { db in
            let rows: [Row]
            if let taskID {
                rows = try Row.fetchAll(db, sql: """
                    SELECT * FROM grants WHERE revoked_at IS NULL AND used_at IS NULL
                      AND expires_at > ? AND (task_id IS NULL OR task_id = ?)
                    ORDER BY id ASC
                    """, arguments: [now.ISO8601Format(), taskID])
            } else {
                rows = try Row.fetchAll(db, sql: """
                    SELECT * FROM grants WHERE revoked_at IS NULL AND used_at IS NULL
                      AND expires_at > ? ORDER BY id ASC
                    """, arguments: [now.ISO8601Format()])
            }
            return rows.map { row in
                ApprovalGrant(
                    approvalID: row["approval_id"], taskID: row["task_id"],
                    tool: row["tool"], action: row["action"], target: row["target"],
                    workspace: row["workspace"],
                    expiresAt: ISO8601DateFormatter().date(from: row["expires_at"]) ?? now
                )
            }
        }
    }
}
