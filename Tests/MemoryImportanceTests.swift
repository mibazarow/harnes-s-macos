import XCTest
@testable import Harness

/// R47: importance has three meaningful levels, can be set explicitly through
/// `memory_add`, and a critical record is not demoted just because nobody read it yet.
final class MemoryImportanceTests: XCTestCase {
    private var database: AppDatabase!
    private var memory: MemoryService!

    override func setUpWithError() throws {
        database = try AppDatabase(inMemory: true)
        memory = MemoryService(database: database)
    }

    private static func aged(_ days: Int) -> String {
        ISO8601DateFormatter().string(from: Date().addingTimeInterval(-Double(days) * 86_400))
    }

    private func registry(_ userMessage: String) -> ToolRegistry {
        ToolRegistry(
            workspace: URL(fileURLWithPath: NSTemporaryDirectory()),
            currentUserMessage: userMessage,
            memory: memory, embeddings: nil, secrets: nil, skills: nil, mcp: nil
        )
    }

    func testImportanceFactorHasThreeLevels() {
        XCTAssertEqual(MemoryRanker.importanceFactor(0), 0.5, accuracy: 0.0001)
        XCTAssertEqual(MemoryRanker.importanceFactor(1), 1.0, accuracy: 0.0001)
        XCTAssertEqual(MemoryRanker.importanceFactor(2), 1.5, accuracy: 0.0001)
        XCTAssertEqual(MemoryRanker.importanceFactor(3), 1.5, accuracy: 0.0001)
    }

    func testMemoryAddSetsCriticalWithAnExplicitFlag() async throws {
        let tools = registry("Запомни: никогда не пушить в мастер")
        let result = try await tools.memoryAdd([
            "text": "Никогда не пушить в мастер",
            "quote": "никогда не пушить в мастер",
            "critical": true
        ])
        XCTAssertFalse(result.isError, result.output)

        let saved = try await memory.list()
        XCTAssertEqual(saved.first?.importance, 2)
    }

    func testUnverifiedClaimStaysLevelZeroEvenWhenMarkedCritical() async throws {
        let tools = registry("Запомни: релиз выложен")
        let result = try await tools.memoryAdd([
            "text": "Релиз 1.0.1 выложен",
            "quote": "релиз выложен",
            "critical": true
        ])
        XCTAssertFalse(result.isError, result.output)

        let saved = try await memory.list()
        XCTAssertEqual(saved.first?.importance, 1, "непроверенный результат не становится правилом")
        XCTAssertEqual(saved.first?.trust, "unverified")
    }

    func testCriticalRecordIsNotDemotedForBeingUnread() async throws {
        let critical = try await memory.add("Никогда не менять подпись релиза", importance: 2)
        let stamp = Self.aged(90)
        try await database.queue.write { db in
            try db.execute(
                sql: "UPDATE memory SET created_at = ? WHERE id = ?",
                arguments: [stamp, critical.id]
            )
        }

        _ = try await memory.demoteUnread()
        let reloaded = try await memory.item(id: critical.id)
        XCTAssertEqual(reloaded?.importance, 2, "критичное правило не должно исчезать из промпта")
    }

    func testRestatementKeepsCriticalLevel() async throws {
        let first = try await memory.add("Правило безопасности", importance: 2)
        let restated = try await memory.add("Правило безопасности", importance: 1)

        XCTAssertEqual(restated.id, first.id)
        XCTAssertEqual(restated.importance, 2, "обычное повторение не понижает критичное")
    }

    func testExplicitCriticalRaisesAnExistingRecord() async throws {
        _ = try await memory.add("Договор с заказчиком", importance: 1)
        let promoted = try await memory.add("Договор с заказчиком", importance: 2)

        XCTAssertEqual(promoted.importance, 2)
    }

    func testExplicitZeroStillDowngrades() async throws {
        _ = try await memory.add("Договор с заказчиком", importance: 2)
        let downgraded = try await memory.add("Договор с заказчиком", importance: 0)

        XCTAssertEqual(downgraded.importance, 0, "явное понижение остаётся возможным")
    }

    func testCriticalRecordsGoAboveOrdinaryOnesInsideTheSameArea() async throws {
        let ordinary = try await memory.add("Обычный факт про сервер", area: "fact")
        let critical = try await memory.add("Критичный факт про сервер", area: "fact", importance: 2)
        try await memory.touch(ids: [ordinary.id, critical.id])

        let prompt = try await memory.forPrompt()

        let criticalIndex = try XCTUnwrap(prompt.firstIndex { $0.id == critical.id })
        let ordinaryIndex = try XCTUnwrap(prompt.firstIndex { $0.id == ordinary.id })
        XCTAssertLessThan(criticalIndex, ordinaryIndex)
    }
}
