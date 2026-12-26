import XCTest
@testable import Harness

/// R74: the receipt survives a restart and manual controls change one record only.
@MainActor
final class MemoryReceiptTests: XCTestCase {
    func testReceiptIsPersistedWithTheMessage() async throws {
        let services = AppServices(database: try AppDatabase(inMemory: true))
        let chat = ChatStore(services: services)
        let assistant = chat.appendAssistant()
        let receipt = MemoryReceipt(
            included: [1, 2], queryIncluded: [3], omitted: 4,
            mode: "query", reason: "гибридный поиск", incomplete: false
        )
        chat.messages[chat.messages.firstIndex { $0.id == assistant }!].memoryReceipt = receipt
        chat.append("ответ", to: assistant)
        chat.finish(assistant)
        await chat.flushPersistence()

        let reloaded = ChatStore(services: services)
        await reloaded.loadHistory()
        let restored = try XCTUnwrap(reloaded.messages.last)
        XCTAssertEqual(restored.memoryReceipt, receipt)
    }

    func testManualPinAndImportanceAffectOneRecord() async throws {
        let memory = MemoryService(database: try AppDatabase(inMemory: true))
        let first = try await memory.add("Первая запись")
        let second = try await memory.add("Вторая запись")
        try await memory.setPinned(id: first.id, pinned: true)
        try await memory.setImportance(id: first.id, importance: 2)

        let reloaded = try await memory.item(id: first.id)
        XCTAssertEqual(reloaded?.pinned, true)
        XCTAssertEqual(reloaded?.importance, 2)
        let untouched = try await memory.item(id: second.id)
        XCTAssertEqual(untouched?.pinned, false)
        XCTAssertEqual(untouched?.importance, 1)
    }
}
