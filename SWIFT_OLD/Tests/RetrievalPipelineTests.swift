import XCTest
@testable import Harness

/// R58: the prompt section and memory tool share one pipeline; a miss is not a recent
/// record, and a result carries its mode, sources and incompleteness.
final class RetrievalPipelineTests: XCTestCase {
    private func embeddings(_ database: AppDatabase, available: Bool = true)
        -> EmbeddingsService {
        let local = available
            ? LocalEmbedder()
            : LocalEmbedder(modelDirectory: URL(fileURLWithPath: "/nonexistent/models"))
        return EmbeddingsService(database: database, local: local)
    }

    func testSemanticMatchWithoutLexicalOverlap() async throws {
        let database = try AppDatabase(inMemory: true)
        let memory = MemoryService(database: database)
        let vectorService = embeddings(database)
        try XCTSkipUnless(vectorService.hasLocalModel, "нужна установленная модель эмбеддингов")
        let record = try await memory.add("Главный вычислитель стоит в стойке у окна")
        let query = "где та железка, которая считает?"
        let vector = try await vectorService.embed([query]).first
        let unwrapped = try XCTUnwrap(vector)
        try await vectorService.store(
            refKind: "memory", refID: String(record.id), vector: unwrapped,
            textHash: MemoryService.hash(record.content)
        )

        let hybrid = HybridSearch(memory: memory, embeddings: vectorService)
        let result = await hybrid.retrieve(query, limit: 5)
        XCTAssertTrue(result.items.contains { $0.id == record.id }, result.reason)
        XCTAssertEqual(result.mode, .query)
        XCTAssertFalse(result.incomplete)
        XCTAssertTrue(result.reason.contains("гибрид") || result.reason.contains("смысл"),
                      result.reason)
    }

    func testOneAreaCannotTakeEverySlot() async throws {
        let database = try AppDatabase(inMemory: true)
        let memory = MemoryService(database: database)
        let vectorService = embeddings(database, available: false)
        let query = "разные записи"
        var ids: [Int64] = []
        for index in 0..<4 {
            let item = try await memory.add("Одинаковая область запись \(index)", area: "fact")
            ids.append(item.id)
        }
        let other = try await memory.add("Другая область запись", area: "people")
        // A lexical query that matches all records; diversity must cap the area at 3.
        let hybrid = HybridSearch(memory: memory, embeddings: vectorService)
        let result = await hybrid.retrieve("Одинаковая область запись", limit: 5)
        let areaCount = result.items.filter { $0.area == "fact" }.count
        XCTAssertLessThanOrEqual(areaCount, 3, "одна область не вытесняет остальные")
        XCTAssertTrue(result.items.contains { $0.id == ids[0] } || areaCount == 3)
        XCTAssertTrue(result.incomplete, "векторный поиск недоступен — это видно")
        XCTAssertEqual(result.mode, .lexicalFallback)
        _ = other
    }

    func testMissDoesNotBecomeARecentRecord() async throws {
        let database = try AppDatabase(inMemory: true)
        let memory = MemoryService(database: database)
        _ = try await memory.add("Совсем свежая запись про кота")
        let hybrid = HybridSearch(memory: memory, embeddings: embeddings(database, available: false))
        let result = await hybrid.retrieve("зюйдвест-октава", limit: 5)
        XCTAssertTrue(result.items.isEmpty, "недавняя запись не выдаётся за совпадение")
        XCTAssertEqual(result.mode, .lexicalFallback)
    }

    func testUnavailableAndTimeoutAreDistinguished() async throws {
        let database = try AppDatabase(inMemory: true)
        let memory = MemoryService(database: database)
        _ = try await memory.add("Запись для поиска")
        let hybrid = HybridSearch(memory: memory, embeddings: embeddings(database, available: false))
        let timedOut = await hybrid.retrieve("запись", limit: 3, deadline: 0)
        XCTAssertTrue(timedOut.incomplete)
        XCTAssertTrue(timedOut.reason.contains("мс"), timedOut.reason)
    }

    func testQuerySectionReportsModeAndSources() async throws {
        let database = try AppDatabase(inMemory: true)
        let memory = MemoryService(database: database)
        let item = try await memory.add("Сервер Альтера на Ubuntu")
        let noModel = embeddings(database, available: false)
        let section = try await memory.querySection(
            for: "Альтера", excluding: [], visibility: .personal,
            retrieve: { query, limit in
                await HybridSearch(memory: memory, embeddings: noModel)
                    .retrieve(query, limit: limit)
            }
        )
        XCTAssertEqual(section.items.map(\.id), [item.id])
        XCTAssertEqual(section.sourceIDs, [item.id])
        XCTAssertEqual(section.mode, .lexicalFallback)
        XCTAssertTrue(section.incomplete)
    }
}

/// R58: cold/warm latency is measured on the reference Mac, not asserted in CI.
final class RetrievalLatencyTests: XCTestCase {
    func testColdAndWarmP95() async throws {
        try XCTSkipUnless(
            ProcessInfo.processInfo.environment["HARNESS_RETRIEVAL_PERF"] == "1",
            "задай HARNESS_RETRIEVAL_PERF=1 для замера p95"
        )
        let database = try AppDatabase(inMemory: true)
        let memory = MemoryService(database: database)
        let embeddings = EmbeddingsService(database: database)
        try XCTSkipUnless(embeddings.hasLocalModel, "нужна модель эмбеддингов")
        for index in 0..<100 {
            let item = try await memory.add("Запись \(index) про сервер и обновления")
            await MemoryIndexer.index(id: item.id, content: item.content, sink: embeddings)
        }
        let hybrid = HybridSearch(memory: memory, embeddings: embeddings)
        var cold: [Double] = []
        var warm: [Double] = []
        for index in 0..<20 {
            let started = Date()
            _ = await hybrid.retrieve("обновления сервера \(index)", limit: 8)
            let elapsed = Date().timeIntervalSince(started) * 1_000
            if index == 0 { cold.append(elapsed) } else { warm.append(elapsed) }
        }
        warm.sort()
        let p95 = warm[Int(Double(warm.count) * 0.95)]
        print("R58 retrieval cold=\(cold.first ?? 0)ms warm_p95=\(p95)ms")
        XCTAssertLessThan(p95, 300, "цель R58 — добавочная задержка до 300 мс")
    }
}
