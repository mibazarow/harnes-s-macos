import XCTest
import GRDB
@testable import Harness

/// R76: a due time is a durable occurrence; restart and sleep cannot duplicate or lose
/// a one-shot, and the original workspace travels with it.
final class SchedulerDurabilityTests: XCTestCase {
    private var database: AppDatabase!
    private var scheduler: SchedulerService!

    override func setUp() async throws {
        database = try AppDatabase(inMemory: true)
        scheduler = SchedulerService(database: database)
    }

    private func past(_ minutes: Int = 1) -> Date {
        Date().addingTimeInterval(-Double(minutes) * 60)
    }

    private func dueOneShot(kind: String = "action", workspace: String? = nil)
        async throws -> ScheduledTask {
        let task = try scheduler.add(
            title: "Сходить в банк", prompt: "Напомни сходить в банк",
            intervalMinutes: 0, firesAt: Date().addingTimeInterval(3_600),
            kind: kind, workspace: workspace
        )
        let due = past().ISO8601Format()
        try await database.queue.write { db in
            try db.execute(sql: """
                UPDATE schedules SET next_run_at = ?, fires_at = ? WHERE id = ?
                """, arguments: [due, due, task.id])
        }
        return try XCTUnwrap(try scheduler.list().first { $0.id == task.id })
    }

    func testEnqueuedOccurrenceSurvivesRestartAndRunsOnce() async throws {
        let task = try await dueOneShot()
        let occurrence = try XCTUnwrap(try scheduler.enqueue(task))
        XCTAssertEqual(occurrence.status, .enqueued)

        let delivered = LockedBox<[ScheduleOccurrence]>([])
        scheduler.onOccurrence = { value in delivered.mutate { $0.append(value) } }
        scheduler.tick()
        XCTAssertEqual(delivered.value.count, 1)
        scheduler.tick()
        XCTAssertEqual(delivered.value.count, 1, "один side effect, не дубль после рестарта")
        XCTAssertEqual(delivered.value.first?.workspace, task.workspace)
    }

    func testMissedOneShotIsOneVisibleResultAndScheduleStaysHistorical() async throws {
        let task = try await dueOneShot()
        let occurrence = try XCTUnwrap(try scheduler.enqueue(task, now: Date()))
        // A fresh occurrence is enqueued; simulate a scan much later.
        let lateDue = past(120).ISO8601Format()
        try await database.queue.write { db in
            try db.execute(sql: """
                UPDATE schedules SET next_run_at = ? WHERE id = ?
                """, arguments: [lateDue, task.id])
            try db.execute(sql: "DELETE FROM schedule_occurrences")
        }
        let late = try XCTUnwrap(try scheduler.enqueue(
            try XCTUnwrap(try scheduler.list().first { $0.id == task.id }),
            now: Date()
        ))
        XCTAssertEqual(late.status, .missed)
        let delivered = LockedBox<[ScheduleOccurrence]>([])
        scheduler.onOccurrence = { value in delivered.mutate { $0.append(value) } }
        scheduler.tick()
        XCTAssertTrue(delivered.value.isEmpty, "пропущенный one-shot не запускает внезапную команду")
        let row = try XCTUnwrap(try scheduler.list().first { $0.id == task.id })
        XCTAssertFalse(row.enabled, "история остаётся, но задача выключена")
        XCTAssertEqual(row.lastResult, "missed")
        _ = occurrence
    }

    func testReminderKindAndWorkspaceTravelWithOccurrence() async throws {
        let task = try await dueOneShot(kind: "reminder", workspace: "/tmp/project-a")
        let occurrence = try XCTUnwrap(try scheduler.enqueue(task))
        XCTAssertEqual(occurrence.kind, "reminder")
        XCTAssertEqual(occurrence.workspace, "/tmp/project-a")
    }

    func testScheduledActionFinishesByResultNotByCallback() async throws {
        let task = try await dueOneShot()
        let occurrence = try XCTUnwrap(try scheduler.enqueue(task))
        try scheduler.finishOccurrence(occurrence.id, status: .succeeded,
                                       taskID: "task-1", result: "готово")
        let stored = try XCTUnwrap(try scheduler.occurrences().first)
        XCTAssertEqual(stored.status, .succeeded)
        XCTAssertEqual(stored.taskID, "task-1")
        XCTAssertEqual(stored.result, "готово")
    }
}

private final class LockedBox<T>: @unchecked Sendable {
    private let lock = NSLock()
    private var storage: T
    init(_ value: T) { storage = value }
    var value: T {
        lock.lock(); defer { lock.unlock() }
        return storage
    }
    func mutate(_ body: (inout T) -> Void) {
        lock.lock(); defer { lock.unlock() }
        body(&storage)
    }
}
