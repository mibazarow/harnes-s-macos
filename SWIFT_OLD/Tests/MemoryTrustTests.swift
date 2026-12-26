import XCTest
@testable import Harness

/// R61: exposure is not usefulness; trust is not priority; housekeeping archives before
/// it ever deletes, and a critical record survives without being pinned.
final class MemoryTrustTests: XCTestCase {
    private var database: AppDatabase!
    private var memory: MemoryService!

    override func setUp() async throws {
        database = try AppDatabase(inMemory: true)
        memory = MemoryService(database: database)
    }

    private func age(_ id: Int64, days: Int) async throws {
        let stamp = ISO8601DateFormatter().string(
            from: Date().addingTimeInterval(-Double(days) * 86_400)
        )
        try await database.queue.write { db in
            try db.execute(sql: "UPDATE memory SET created_at = ?, updated_at = ? WHERE id = ?",
                           arguments: [stamp, stamp, id])
        }
    }

    func testExposureDoesNotProtectFromDemotionButUseDoes() async throws {
        let shown = try await memory.add("Факт, который много показывали", area: "fact")
        let used = try await memory.add("Факт, который пригодился", area: "fact")
        for _ in 0..<20 { try await memory.touch(ids: [shown.id]) }
        try await memory.touch(ids: [used.id], kind: .used)
        try await age(shown.id, days: 40)
        try await age(used.id, days: 40)

        _ = try await memory.demoteUnread()
        let shownAfter = try await memory.item(id: shown.id)
        let usedAfter = try await memory.item(id: used.id)
        XCTAssertEqual(shownAfter?.importance, 0, "20 показов не равны 20 воспоминаниям")
        XCTAssertEqual(usedAfter?.importance, 1, "явное использование защищает")
    }

    func testCriticalUnpinnedFactSurvivesAYearAndStaysSearchable() async throws {
        let critical = try await memory.add("Никогда не менять подпись релиза", importance: 2)
        try await age(critical.id, days: 400)
        _ = try await memory.demoteUnread(olderThanDays: 30)
        _ = try await memory.pruneUnused(olderThanDays: 90)
        _ = try await memory.gc(olderThanDays: 180)

        let reloaded = try await memory.item(id: critical.id)
        XCTAssertEqual(reloaded?.archived, false)
        XCTAssertEqual(reloaded?.importance, 2)
        let hits = try await memory.search("подпись релиза")
        XCTAssertTrue(hits.contains { $0.id == critical.id })
    }

    func testHousekeepingSkipsDecisionsConfirmedAndUsefulRecords() async throws {
        let decision = try await memory.add("Решение: релиз по пятницам", area: "decision")
        let confirmed = try await memory.add("Подтверждённый факт", quote: "факт",
                                              quoteVerified: true)
        let useful = try await memory.add("Полезная запись")
        try await memory.touch(ids: [useful.id], kind: .cited)
        for item in [decision, confirmed, useful] { try await age(item.id, days: 400) }

        let wouldArchive = try await memory.pruneUnused(olderThanDays: 90, dryRun: true)
        XCTAssertEqual(wouldArchive, 0, "решения/confirmed/полезное не трогаем")
        let archived = try await memory.pruneUnused(olderThanDays: 90)
        XCTAssertEqual(archived, 0)
        for item in [decision, confirmed, useful] {
            let reloaded = try await memory.item(id: item.id)
            XCTAssertEqual(reloaded?.archived, false)
        }
    }

    func testFeedbackChangesTrustNotPopularityAndCorrectionSupersedes() async throws {
        let wrong = try await memory.add("Порт приложения 3000")
        let hitsBefore = wrong.hits

        let confirmed = try await memory.feedback(id: wrong.id, verdict: "correct")
        XCTAssertEqual(confirmed?.trust, "confirmed")
        XCTAssertEqual(confirmed?.hits, hitsBefore)

        let corrected = try await memory.feedback(
            id: wrong.id, verdict: "incorrect", correction: "Порт приложения 4000"
        )
        let replacement = try XCTUnwrap(corrected)
        XCTAssertNotEqual(replacement.id, wrong.id)
        XCTAssertEqual(replacement.content, "Порт приложения 4000")
        XCTAssertEqual(replacement.trust, "confirmed")
        let successor = try await memory.successor(of: wrong.id)
        XCTAssertEqual(successor, replacement.id)

        let old = try await memory.item(id: wrong.id)
        XCTAssertEqual(old?.trust, "incorrect")
        XCTAssertEqual(old?.hits, hitsBefore, "обратная связь не накручивает hits")

        let events = try await memory.events(for: wrong.id)
        XCTAssertTrue(events.contains { $0.kind == "feedback_correct" })
        XCTAssertTrue(events.contains { $0.kind == "feedback_incorrect" })
    }

    func testEventsDistinguishExposedFromRetrieved() async throws {
        let item = try await memory.add("Событийная запись")
        try await memory.touch(ids: [item.id], kind: .exposed, requestID: "r1")
        try await memory.touch(ids: [item.id], kind: .retrieved, requestID: "r2")
        let events = try await memory.events(for: item.id)
        XCTAssertEqual(Set(events.map(\.kind)), ["exposed", "retrieved"])
        let reloaded = try await memory.item(id: item.id)
        XCTAssertEqual(reloaded?.hits, 2, "hits — legacy-счётчик показов")
    }
}
