import XCTest
@testable import Harness

/// R46: the prompt's stable block stays byte-identical, and the current question gets a
/// separate tail with the records relevance actually found.
final class MemoryQuerySectionTests: XCTestCase {
    private var database: AppDatabase!
    private var memory: MemoryService!

    override func setUpWithError() throws {
        database = try AppDatabase(inMemory: true)
        memory = MemoryService(database: database)
    }

    private func makeSearchable(_ items: [MemoryItem]) async throws {
        try await memory.touch(ids: items.map(\.id))
    }

    func testQuerySectionHoldsRecordsAboutTheQuestion() async throws {
        let altera = try await memory.add(
            "Альтера хранит резервные копии в Казани", area: "fact"
        )
        let milk = try await memory.add("Купить молоко и хлеб", area: "fact")

        let selection = try await memory.forPromptWithOverflow(query: "Альтера")

        XCTAssertTrue(
            selection.queryItems.contains { $0.id == altera.id },
            "запись про Альтеру должна попасть в хвост промпта"
        )
        XCTAssertFalse(
            selection.queryItems.contains { $0.id == milk.id },
            "нерелевантная запись не должна попадать в секцию вопроса"
        )
    }

    func testStableBlockIgnoresTheQuestion() async throws {
        let server = try await memory.add("Сервер хранит резервные копии", area: "fact")
        let milk = try await memory.add("Купить молоко и хлеб", area: "fact")
        try await makeSearchable([server, milk])

        let aboutServer = try await memory.forPromptWithOverflow(query: "сервер")
        let aboutMilk = try await memory.forPromptWithOverflow(query: "молоко")

        XCTAssertEqual(
            aboutServer.items.map(\.id), aboutMilk.items.map(\.id),
            "стабильная часть не должна зависеть от вопроса хода"
        )
        XCTAssertFalse(aboutServer.items.isEmpty)
    }

    func testRecordAlreadyInStableBlockIsNotRepeatedInTheTail() async throws {
        let altera = try await memory.add(
            "Альтера хранит резервные копии в Казани", area: "fact"
        )
        try await memory.touch(ids: [altera.id])

        let selection = try await memory.forPromptWithOverflow(query: "Альтера")

        XCTAssertTrue(selection.items.contains { $0.id == altera.id }, "запись в стабильной части")
        XCTAssertFalse(
            selection.queryItems.contains { $0.id == altera.id },
            "дубль стабильной записи в хвосте тратит бюджет"
        )
    }

    func testLessonsNeverEnterTheQuerySection() async throws {
        let lesson = try await memory.add(
            "Альтера: никогда не трогать прод без подтверждения", area: "lessons"
        )

        let selection = try await memory.forPromptWithOverflow(query: "Альтера")

        XCTAssertTrue(selection.items.contains { $0.id == lesson.id }, "урок всегда в промпте")
        XCTAssertFalse(selection.queryItems.contains { $0.id == lesson.id })
    }

    func testEmptyQueryLeavesTheBlockWithoutASection() async throws {
        let item = try await memory.add("Сервер хранит резервные копии", area: "fact")
        try await makeSearchable([item])

        let selection = try await memory.forPromptWithOverflow(query: "   ")

        XCTAssertTrue(selection.queryItems.isEmpty)
        XCTAssertTrue(selection.items.contains { $0.id == item.id })
    }

    func testQuerySectionHasItsOwnBudgetAndCountsItsOverflow() async throws {
        for index in 0..<8 {
            let body = "заметка\(index) " + String(repeating: "подробность\(index) ", count: 40)
            _ = try await memory.add(body, area: "fact")
        }

        let selection = try await memory.forPromptWithOverflow(query: "заметка")

        XCTAssertFalse(selection.queryItems.isEmpty)
        XCTAssertLessThan(selection.queryItems.count, 8, "жёсткий бюджет секции должен резать")
        XCTAssertGreaterThan(
            selection.omittedByArea["fact"] ?? 0, 0,
            "не влезшие в секцию записи должны попасть в счётчик"
        )
        XCTAssertEqual(selection.omittedByArea.values.reduce(0, +), selection.omitted)
    }
}
