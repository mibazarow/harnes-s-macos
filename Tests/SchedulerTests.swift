import XCTest
@testable import Harness

final class SchedulerTests: XCTestCase {
    func testMemoryReportScheduleIsCreatedOnlyOnce() throws {
        let scheduler = SchedulerService(database: try AppDatabase(inMemory: true))
        try scheduler.ensureMemoryReportSchedule()
        try scheduler.ensureMemoryReportSchedule()
        let tasks = try scheduler.list()
        XCTAssertEqual(tasks.count, 1)
        XCTAssertEqual(tasks[0].intervalMinutes, 1440)
        XCTAssertEqual(tasks[0].prompt, SchedulerService.memoryReportPrompt)
    }

    func testBusyMemoryReportRemainsDueAndDoesNotEnterAgent() async throws {
        let database = try AppDatabase(inMemory: true)
        let scheduler = SchedulerService(database: database)
        try scheduler.ensureMemoryReportSchedule()
        try await database.queue.write { db in
            try db.execute(sql: "UPDATE schedules SET next_run_at = '2000-01-01T00:00:00Z'")
        }
        let attempted = expectation(description: "read-only handler attempted")
        scheduler.onFire = { _ in XCTFail("Report must not enter the agent") }
        scheduler.onMemoryReport = { attempted.fulfill(); return false }
        scheduler.tick()
        await fulfillment(of: [attempted], timeout: 2)
        XCTAssertEqual(try scheduler.due().count, 1)
    }

    func testTickWithoutConsumerLeavesDurableOccurrence() async throws {
        let database = try AppDatabase(inMemory: true)
        let scheduler = SchedulerService(database: database)
        _ = try scheduler.add(title: "pending", prompt: "deliver", intervalMinutes: 0,
                              firesAt: Date().addingTimeInterval(60))
        try await database.queue.write { db in
            try db.execute(sql: "UPDATE schedules SET next_run_at = '2000-01-01T00:00:00Z'")
        }
        scheduler.tick()
        XCTAssertEqual(try scheduler.due().count, 0, "due time became an occurrence")
        let occurrences = try scheduler.occurrences()
        XCTAssertEqual(occurrences.first?.status, .missed,
                       "без потребителя one-shot не запускается, но помечается missed")
    }

    func testAddListRemove() async throws {
        let database = try AppDatabase()
        let scheduler = SchedulerService(database: database)
        try scheduler.bootstrap()

        let task = try scheduler.add(title: "Проверка сайта", prompt: "Проверь example.com", intervalMinutes: 5)
        XCTAssertEqual(task.title, "Проверка сайта")

        let list = try scheduler.list()
        XCTAssertEqual(list.count, 1)

        try scheduler.setEnabled(id: task.id, enabled: false)
        XCTAssertEqual(try scheduler.list().first?.enabled, false)

        try scheduler.remove(id: task.id)
        XCTAssertTrue(try scheduler.list().isEmpty)
    }

    func testDueOnlyReturnsOverdue() async throws {
        let database = try AppDatabase()
        let scheduler = SchedulerService(database: database)
        try scheduler.bootstrap()

        _ = try scheduler.add(title: "later", prompt: "x", intervalMinutes: 60)
        XCTAssertTrue(try scheduler.due().isEmpty)

        let task = try scheduler.list()[0]
        try scheduler.markRun(task, result: "ok")
        XCTAssertTrue(try scheduler.due().isEmpty)
    }

    func testOneShotFiresOnceAndDisappears() async throws {
        let database = try AppDatabase()
        let scheduler = SchedulerService(database: database)
        let at = Date().addingTimeInterval(3_600)

        let task = try scheduler.add(title: "напомни", prompt: "позвонить", intervalMinutes: 0, firesAt: at)

        XCTAssertTrue(task.isOneShot)
        XCTAssertEqual(try scheduler.list().count, 1)
        XCTAssertTrue(try scheduler.due().isEmpty, "одноразовая задача не должна срабатывать раньше времени")

        // Force it due and fire it the way the scheduler does.
        try await database.queue.write { db in
            try db.execute(
                sql: "UPDATE schedules SET next_run_at = ? WHERE id = ?",
                arguments: [Date().addingTimeInterval(-1).ISO8601Format(), task.id]
            )
        }
        let due = try scheduler.due()
        XCTAssertEqual(due.count, 1)
        try scheduler.markRun(due[0], result: "ok")

        XCTAssertTrue(try scheduler.list().isEmpty, "одноразовая задача удаляется после запуска")
    }

    func testOneShotRejectsATimeInThePast() async throws {
        let scheduler = SchedulerService(database: try AppDatabase())
        XCTAssertThrowsError(
            try scheduler.add(title: "past", prompt: "x", intervalMinutes: 0,
                              firesAt: Date().addingTimeInterval(-60))
        )
    }

    func testChunkingSplitsLongText() {
        let long = String(repeating: "а", count: 5_000)
        let chunks = WorkspaceIndexer.chunk(long, size: 1_000)
        XCTAssertGreaterThan(chunks.count, 3)
        XCTAssertTrue(chunks.allSatisfy { $0.count <= 1_100 })
    }

    func testChunkingSkipsTinyText() {
        XCTAssertTrue(WorkspaceIndexer.chunk("Привет", size: 1_000).isEmpty)
    }
}
