import XCTest
@testable import Harness

/// R63: full-history search is read-only, survives compaction (it reads storage, not the
/// visible transcript), and says when the index is incomplete.
@MainActor
final class HistorySearchTests: XCTestCase {
    private var database: AppDatabase!
    private var history: ChatHistoryService!

    override func setUp() async throws {
        database = try AppDatabase(inMemory: true)
        history = ChatHistoryService(database: database)
    }

    private func add(_ text: String, role: ChatMessage.Role = .user,
                     project: String? = nil, day: Int = 0) async throws -> StoredMessage {
        let created = Date().addingTimeInterval(Double(day) * 86_400)
        _ = try await history.upsert(.init(
            clientID: UUID().uuidString, role: role, text: text, reasoning: nil,
            status: "complete", sequence: nil, projectID: project
        ))
        // `upsert` stamps now; move the row for date filters.
        let row = try await history.recent(limit: 50).first { $0.text == text }
        if let row {
            try await database.queue.write { db in
                try db.execute(sql: "UPDATE messages SET created_at = ? WHERE id = ?",
                               arguments: [created.ISO8601Format(), row.id])
            }
        }
        return try XCTUnwrap(row)
    }

    func testOldRejectedOptionIsFoundWithContext() async throws {
        _ = try await add("обсуждали вариант А", project: "/p")
        let target = try await add("отвергли вариант Б из-за цены", project: "/p")
        _ = try await add("перешли к варианту В", project: "/p")

        let result = try await history.searchHistory(query: "вариант Б", projectID: "/p")
        let hit = try XCTUnwrap(result.hits.first)
        XCTAssertEqual(hit.message.id, target.id)
        XCTAssertTrue(hit.snippet.contains("вариант Б") || hit.message.text.contains("вариант Б"))
        XCTAssertFalse(hit.before.isEmpty || hit.after.isEmpty, "контекст вокруг найден")
        XCTAssertFalse(result.indexIncomplete)
    }

    func testFiltersByRoleProjectAndDate() async throws {
        _ = try await add("ключ проекта в сейфе", project: "/alpha", day: -10)
        _ = try await add("чужой проект", project: "/beta", day: -5)
        _ = try await add("ответ про ключ", role: .assistant, project: "/alpha")

        let alpha = try await history.searchHistory(
            query: "ключ", role: "user", projectID: "/alpha"
        )
        XCTAssertEqual(alpha.hits.count, 1)
        XCTAssertEqual(alpha.hits.first?.message.projectID, "/alpha")

        let old = try await history.searchHistory(
            query: "ключ",
            to: Date().addingTimeInterval(-86_400), projectID: "/alpha"
        )
        XCTAssertEqual(old.hits.count, 1, "вчерашний день")
        let recent = try await history.searchHistory(
            query: "ключ",
            from: Date().addingTimeInterval(-86_400), projectID: "/alpha"
        )
        XCTAssertEqual(recent.hits.first?.message.role, "assistant")
    }

    func testBrokenIndexIsAnExplicitErrorNotAnEmptyAnswer() async throws {
        _ = try await add("непроиндексированное обсуждение")
        try await database.queue.write { db in
            try db.execute(sql: "DROP TABLE messages_fts")
        }
        do {
            _ = try await history.searchHistory(query: "обсуждение")
            XCTFail("сломанный индекс не должен выглядеть как пустая история")
        } catch {
            XCTAssertTrue(error.localizedDescription.contains("messages_fts")
                || error.localizedDescription.contains("no such table"),
                error.localizedDescription)
        }
    }

    func testToolOutputNamesIdsAndDistinguishesFromTheScreen() async throws {
        let message = try await add("старое решение: релиз по пятницам")
        let registry = ToolRegistry(
            workspace: URL(fileURLWithPath: NSTemporaryDirectory()),
            memory: nil, embeddings: nil, secrets: nil, skills: nil, mcp: nil,
            history: history
        )
        let result = await registry.execute(
            ToolCall(id: "1", name: "history_search",
                     arguments: #"{"query":"релиз"}"#)
        )
        XCTAssertFalse(result.isError, result.output)
        XCTAssertTrue(result.output.contains("#\(message.id)"), result.output)
        XCTAssertTrue(result.output.contains("не текущий экран"), result.output)
    }
}

/// R63: the 100k histogram is opt-in; ordinary CI must not build that database.
final class HistorySearchPerfTests: XCTestCase {
    func testHundredThousandMessages() async throws {
        try XCTSkipUnless(
            ProcessInfo.processInfo.environment["HARNESS_HISTORY_PERF"] == "1",
            "задай HARNESS_HISTORY_PERF=1 для нагрузочного прогона"
        )
        let database = try AppDatabase(inMemory: true)
        let history = ChatHistoryService(database: database)
        try await database.queue.write { db in
            for index in 0..<100_000 {
                try db.execute(sql: """
                    INSERT INTO messages (client_id, role, text, created_at, status, sequence)
                    VALUES (?, 'user', ?, ?, 'complete', ?)
                    """, arguments: [
                        "perf-\(index)", "сообщение номер \(index) про сервер",
                        Date().ISO8601Format(), index
                    ])
            }
        }
        var latencies: [Double] = []
        for _ in 0..<20 {
            let started = Date()
            _ = try await history.searchHistory(query: "сервер")
            latencies.append(Date().timeIntervalSince(started) * 1_000)
        }
        latencies.sort()
        let p95 = latencies[Int(Double(latencies.count) * 0.95)]
        print("R63 history_search 100k p95=\(String(format: "%.1f", p95))ms")
    }
}
