import XCTest
@testable import Harness

/// R78: a message has a stable client identity, a logical sequence and a persisted
/// status. A write is not "saved" because a detached task was started.
@MainActor
final class MessageIdentityTests: XCTestCase {
    private var database: AppDatabase!
    private var services: AppServices!
    private var history: ChatHistoryService!

    override func setUp() async throws {
        AgentAbortSignal.shared.clear()
        database = try AppDatabase(inMemory: true)
        services = AppServices(database: database)
        history = services.history
    }

    override func tearDown() async throws {
        AgentAbortSignal.shared.clear()
    }

    func testUpsertIsIdempotentByClientID() async throws {
        let clientID = UUID().uuidString
        var draft = ChatHistoryService.Draft(
            clientID: clientID, role: .assistant, text: "первые слова",
            reasoning: nil, status: "streaming", sequence: 1
        )
        let first = try await history.upsert(draft)
        draft.text = "полный ответ"
        draft.status = "complete"
        let second = try await history.upsert(draft)

        XCTAssertEqual(first, second)
        let stored = try await history.recent(limit: 10)
        XCTAssertEqual(stored.count, 1)
        XCTAssertEqual(stored.first?.text, "полный ответ")
        XCTAssertEqual(stored.first?.status, "complete")
        XCTAssertEqual(stored.first?.clientID, clientID)
    }

    func testLogicalSequenceWinsOverInsertOrder() async throws {
        _ = try await history.upsert(.init(
            clientID: "second", role: .user, text: "второе",
            reasoning: nil, status: "complete", sequence: 2
        ))
        _ = try await history.upsert(.init(
            clientID: "first", role: .user, text: "первое",
            reasoning: nil, status: "complete", sequence: 1
        ))

        let stored = try await history.recent(limit: 10)
        XCTAssertEqual(stored.map(\.text), ["первое", "второе"])
    }

    func testLegacyRowsReadAsComplete() async throws {
        try await database.queue.write { db in
            try db.execute(sql: """
                INSERT INTO messages (role, text, created_at) VALUES ('user', 'старое', ?)
                """, arguments: [Timestamps.now()])
        }
        let stored = try await history.recent(limit: 10)
        let legacy = try XCTUnwrap(stored.first)
        XCTAssertEqual(legacy.status, "complete")
        XCTAssertNil(legacy.clientID)
    }

    func testStopPersistsPartialAnswerAndCancelledQueue() async throws {
        let chat = ChatStore(services: services)
        chat.isStreaming = true
        let assistant = chat.appendAssistant()
        chat.append("половина ответа", to: assistant)
        chat.send("не отправлять")
        XCTAssertEqual(chat.queuedCount, 1)
        chat.stop()
        await chat.flushPersistence()

        let stored = try await history.recent(limit: 20)
        let assistantRow = try XCTUnwrap(stored.first { $0.role == "assistant" })
        XCTAssertEqual(assistantRow.status, "cancelled")
        XCTAssertEqual(assistantRow.text, "половина ответа")
        let queuedRow = try XCTUnwrap(stored.first { $0.text == "не отправлять" })
        XCTAssertEqual(queuedRow.status, "cancelled")

        // The cancelled request must not be replayed as an executed user message.
        chat.messages = [ChatMessage(role: .user, text: "не отправлять", state: .cancelled)]
        XCTAssertTrue(chat.promptMessages.isEmpty)
    }

    func testRestoreKeepsCancelledStatus() async throws {
        _ = try await history.upsert(.init(
            clientID: "cancelled", role: .user, text: "отменено",
            reasoning: nil, status: "cancelled", sequence: 1
        ))
        let chat = ChatStore(services: services)
        await chat.loadHistory()
        let restored = try XCTUnwrap(chat.messages.first { $0.text == "отменено" })
        XCTAssertEqual(restored.state, .cancelled)
        XCTAssertTrue(chat.promptMessages.isEmpty)
    }

    func testWriteConfirmationAndFailureAreVisibleOnTheBubble() async throws {
        let chat = ChatStore(services: services)
        let user = ChatMessage(role: .user, text: "сохрани меня")
        chat.messages = [user]
        chat.persist(user)
        await chat.flushPersistence()
        XCTAssertEqual(chat.messages.first?.saveState, .saved)
        XCTAssertNotNil(chat.messages.first?.persistedID)

        try await database.queue.write { db in
            try db.execute(sql: "DROP TABLE messages")
        }
        let lost = ChatMessage(role: .user, text: "не сохранится")
        chat.messages.append(lost)
        chat.persist(lost)
        await chat.flushPersistence()
        XCTAssertEqual(chat.messages.last?.saveState, .failed)
        XCTAssertNil(chat.messages.last?.persistedID)
    }
}
