import Foundation
import GRDB
import Observation

struct ScheduledTask: Identifiable, Sendable, Equatable {
    let id: Int64
    var title: String
    var prompt: String
    var intervalMinutes: Int
    var lastRunAt: String?
    var nextRunAt: String
    var enabled: Bool
    var lastResult: String?
    /// Absolute firing time for a one-shot task; nil means a repeating interval.
    var firesAt: String?
    var kind: String = "action"
    var workspace: String?
    var missedPolicy: String = "skip"

    var isOneShot: Bool { firesAt != nil }
}

struct ScheduleOccurrence: Identifiable, Sendable, Equatable {
    enum Status: String, Sendable {
        case due, enqueued, running, succeeded, failed, missed
    }
    let id: String
    let scheduleID: Int64
    let dueAt: String
    var status: Status
    let kind: String
    let title: String
    let prompt: String
    let workspace: String?
    var taskID: String?
    var result: String?
}

/// Interval-based scheduler persisted in SQLite. No cron parsing: keep it dumb.
@Observable
final class SchedulerService: @unchecked Sendable {
    private let database: AppDatabase
    private var timer: Task<Void, Never>?

    var onFire: (@Sendable (ScheduledTask) -> Void)?
    var onOccurrence: (@Sendable (ScheduleOccurrence) -> Void)?
    static let memoryReportPrompt = "harness:memory-report"
    var onMemoryReport: (@Sendable () async -> Bool)?
    private let reportLock = NSLock()
    private var reportRunning = false

    func ensureMemoryReportSchedule() throws {
        guard try !list().contains(where: { $0.prompt == Self.memoryReportPrompt }) else { return }
        _ = try add(title: "Ежедневный отчёт памяти", prompt: Self.memoryReportPrompt, intervalMinutes: 1440)
    }

    private func claimReport() -> Bool {
        reportLock.lock(); defer { reportLock.unlock() }
        guard !reportRunning else { return false }
        reportRunning = true
        return true
    }

    private func releaseReport() {
        reportLock.lock(); defer { reportLock.unlock() }
        reportRunning = false
    }

    init(database: AppDatabase) {
        self.database = database
    }

    /// Tables come from the v9 migration; nothing to create at runtime.
    func bootstrap() throws {}

    func list() throws -> [ScheduledTask] {
        try database.queue.read { db in
            try Row.fetchAll(db, sql: "SELECT * FROM schedules ORDER BY id")
                .map(Self.task(from:))
        }
    }

    @discardableResult
    func add(
        title: String,
        prompt: String,
        intervalMinutes: Int,
        firesAt: Date? = nil,
        kind: String = "action",
        workspace: String? = nil,
        missedPolicy: String = "skip"
    ) throws -> ScheduledTask {
        if let firesAt, firesAt <= Date() {
            throw NSError(domain: "Harness", code: 1, userInfo: [
                NSLocalizedDescriptionKey: "Время запуска уже прошло: \(firesAt.ISO8601Format())"
            ])
        }
        // A one-shot keeps interval_minutes = 0: it never repeats and the column is
        // NOT NULL, so the value must be something, and 0 reads as "not periodic".
        let minutes = firesAt == nil ? max(intervalMinutes, 1) : 0
        let next = firesAt ?? Date().addingTimeInterval(Double(minutes) * 60)
        let nextString = next.ISO8601Format()

        let id: Int64 = try database.queue.write { db in
            try db.execute(sql: """
                INSERT INTO schedules (title, prompt, interval_minutes, next_run_at, enabled,
                    fires_at, kind, workspace, missed_policy)
                VALUES (?, ?, ?, ?, 1, ?, ?, ?, ?)
                """, arguments: [title, prompt, minutes, nextString, firesAt?.ISO8601Format(),
                                 kind, workspace ?? WorkspaceBookmarks.current().path,
                                 missedPolicy])
            return db.lastInsertedRowID
        }

        return ScheduledTask(
            id: id,
            title: title,
            prompt: prompt,
            intervalMinutes: minutes,
            lastRunAt: nil,
            nextRunAt: nextString,
            enabled: true,
            lastResult: nil,
            firesAt: firesAt?.ISO8601Format(),
            kind: kind,
            workspace: workspace ?? WorkspaceBookmarks.current().path,
            missedPolicy: missedPolicy
        )
    }

    func remove(id: Int64) throws {
        try database.queue.write { db in
            try db.execute(sql: "DELETE FROM schedules WHERE id = ?", arguments: [id])
        }
    }

    func setEnabled(id: Int64, enabled: Bool) throws {
        try database.queue.write { db in
            try db.execute(
                sql: "UPDATE schedules SET enabled = ? WHERE id = ?",
                arguments: [enabled ? 1 : 0, id]
            )
        }
    }

    func due() throws -> [ScheduledTask] {
        let now = Date().ISO8601Format()
        return try database.queue.read { db in
            try Row.fetchAll(
                db,
                sql: "SELECT * FROM schedules WHERE enabled = 1 AND next_run_at <= ? ORDER BY next_run_at",
                arguments: [now]
            ).map(Self.task(from:))
        }
    }

    func markRun(_ task: ScheduledTask, result: String) throws {
        // One-shot tasks delete themselves after firing: keeping a row whose time has
        // passed would make `due()` return it forever.
        if task.isOneShot {
            try database.queue.write { db in
                try db.execute(sql: "DELETE FROM schedules WHERE id = ?", arguments: [task.id])
            }
            return
        }
        let next = Date().addingTimeInterval(Double(task.intervalMinutes) * 60)
        try database.queue.write { db in
            try db.execute(sql: """
                UPDATE schedules
                SET last_run_at = ?, next_run_at = ?, last_result = ?
                WHERE id = ?
                """, arguments: [Timestamps.now(), next.ISO8601Format(), String(result.prefix(500)), task.id])
        }
    }

    func start(intervalSeconds: Double = 30) {
        guard timer == nil else { return }

        timer = Task.detached(priority: .utility) { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(intervalSeconds))
                guard let self, !Task.isCancelled else { break }
                self.tick()
            }
        }
    }

    func stop() {
        timer?.cancel()
        timer = nil
    }

    func tick(now: Date = Date()) {
        // R76: enqueued occurrences from a crash or a sleeping Mac are delivered first;
        // the atomic status change prevents a second delivery.
        if let pending = try? claimEnqueued() {
            for occurrence in pending { onOccurrence?(occurrence) }
        }
        guard let tasks = try? due(), !tasks.isEmpty else { return }
        for task in tasks {
            if task.prompt == Self.memoryReportPrompt {
                guard let onMemoryReport, claimReport() else { continue }
                Task { [weak self] in
                    defer { self?.releaseReport() }
                    if await onMemoryReport() {
                        try? self?.markRun(task, result: "Отчёт сохранён; память не изменена")
                    }
                }
                continue
            }
            if let occurrence = (try? enqueue(task, now: now)) ?? nil {
                if occurrence.status == .missed {
                    // One visible result after sleep, not a storm of identical tasks.
                    continue
                }
                try? finishOccurrence(occurrence.id, status: .running)
                var claimed = occurrence
                claimed.status = .running
                onOccurrence?(claimed)
                onFire?(task)
            }
            try? scheduleNext(task, now: now)
        }
    }

    /// R76: atomic claim. The unique (schedule, due_at) row means a crash between
    /// enqueue and run cannot duplicate the side effect on restart.
    func enqueue(_ task: ScheduledTask, now: Date = Date()) throws -> ScheduleOccurrence? {
        let dueDate = ISO8601DateFormatter().date(from: task.nextRunAt) ?? now
        let late = now.timeIntervalSince(dueDate)
        let grace: TimeInterval = 10 * 60
        let missed = task.isOneShot && late > grace
        let status: ScheduleOccurrence.Status = missed ? .missed : .enqueued
        let occurrence = ScheduleOccurrence(
            id: UUID().uuidString, scheduleID: task.id, dueAt: task.nextRunAt,
            status: status, kind: task.kind, title: task.title, prompt: task.prompt,
            workspace: task.workspace, taskID: nil,
            result: missed ? "Пропущено, пока приложение не работало" : nil
        )
        var inserted = false
        try database.queue.write { db in
            try db.execute(sql: """
                INSERT OR IGNORE INTO schedule_occurrences (id, schedule_id, due_at, status,
                    kind, title, prompt, workspace, claimed_at, finished_at, result)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """, arguments: [
                    occurrence.id, task.id, task.nextRunAt, status.rawValue, task.kind,
                    task.title, task.prompt, task.workspace,
                    status == .enqueued ? now.ISO8601Format() : nil,
                    status == .missed ? now.ISO8601Format() : nil,
                    occurrence.result
                ])
            inserted = db.changesCount > 0
        }
        guard inserted else { return nil }
        if missed {
            try? database.queue.write { db in
                try db.execute(sql: """
                    UPDATE schedules SET enabled = 0, last_run_at = ?, last_result = ?
                    WHERE id = ?
                    """, arguments: [now.ISO8601Format(), "missed", task.id])
            }
        }
        return occurrence
    }

    private func scheduleNext(_ task: ScheduledTask, now: Date = Date()) throws {
        if task.isOneShot {
            try database.queue.write { db in
                try db.execute(sql: """
                    UPDATE schedules SET enabled = 0, last_run_at = ?, last_result = ?
                    WHERE id = ?
                    """, arguments: [now.ISO8601Format(), "enqueued", task.id])
            }
            return
        }
        let next = now.addingTimeInterval(Double(task.intervalMinutes) * 60)
        try database.queue.write { db in
            try db.execute(sql: """
                UPDATE schedules SET last_run_at = ?, next_run_at = ?, last_result = ?
                WHERE id = ?
                """, arguments: [now.ISO8601Format(), next.ISO8601Format(),
                                 "enqueued", task.id])
        }
    }

    private func claimEnqueued() throws -> [ScheduleOccurrence] {
        try database.queue.write { db -> [ScheduleOccurrence] in
            let rows = try Row.fetchAll(db, sql: """
                SELECT * FROM schedule_occurrences WHERE status = 'enqueued'
                ORDER BY due_at LIMIT 5
                """)
            for row in rows {
                try db.execute(sql: """
                    UPDATE schedule_occurrences SET status = 'running', claimed_at = ?
                    WHERE id = ?
                    """, arguments: [Date().ISO8601Format(), row["id"] as String])
            }
            return rows.map { row in
                ScheduleOccurrence(
                    id: row["id"], scheduleID: row["schedule_id"], dueAt: row["due_at"],
                    status: .running, kind: row["kind"], title: row["title"],
                    prompt: row["prompt"], workspace: row["workspace"],
                    taskID: row["task_id"], result: row["result"]
                )
            }
        }
    }

    func finishOccurrence(_ id: String, status: ScheduleOccurrence.Status,
                          taskID: String? = nil, result: String? = nil,
                          now: Date = Date()) throws {
        try database.queue.write { db in
            try db.execute(sql: """
                UPDATE schedule_occurrences SET status = ?, task_id = ?, result = ?,
                    finished_at = ?
                WHERE id = ?
                """, arguments: [status.rawValue, taskID, result.map { String($0.prefix(500)) },
                                 now.ISO8601Format(), id])
        }
    }

    func occurrences(status: ScheduleOccurrence.Status? = nil,
                     limit: Int = 50) throws -> [ScheduleOccurrence] {
        try database.queue.read { db in
            let sql = status == nil
                ? "SELECT * FROM schedule_occurrences ORDER BY due_at DESC LIMIT \(limit)"
                : "SELECT * FROM schedule_occurrences WHERE status = ? ORDER BY due_at DESC LIMIT \(limit)"
            let rows = status == nil
                ? try Row.fetchAll(db, sql: sql)
                : try Row.fetchAll(db, sql: sql, arguments: [status!.rawValue])
            return rows.map { row in
                ScheduleOccurrence(
                    id: row["id"], scheduleID: row["schedule_id"], dueAt: row["due_at"],
                    status: ScheduleOccurrence.Status(rawValue: row["status"]) ?? .failed,
                    kind: row["kind"], title: row["title"], prompt: row["prompt"],
                    workspace: row["workspace"], taskID: row["task_id"],
                    result: row["result"]
                )
            }
        }
    }

    private static func task(from row: Row) -> ScheduledTask {
        ScheduledTask(
            id: row["id"],
            title: row["title"],
            prompt: row["prompt"],
            intervalMinutes: row["interval_minutes"],
            lastRunAt: row["last_run_at"],
            nextRunAt: row["next_run_at"],
            enabled: (row["enabled"] as Int) == 1,
            lastResult: row["last_result"],
            firesAt: row["fires_at"],
            kind: row["kind"] ?? "action",
            workspace: row["workspace"],
            missedPolicy: row["missed_policy"] ?? "skip"
        )
    }
}
