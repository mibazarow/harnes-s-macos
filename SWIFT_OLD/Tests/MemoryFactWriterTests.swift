import XCTest
@testable import Harness

/// R35.1: an extracted fact that restates an existing one replaces it, not duplicates it.
final class MemoryFactWriterTests: XCTestCase {
    private var database: AppDatabase!
    private var memory: MemoryService!

    override func setUpWithError() throws {
        database = try AppDatabase(inMemory: true)
        memory = MemoryService(database: database)
    }

    private func candidate(
        _ content: String,
        quote: String,
        area: String = "fact"
    ) -> FactExtraction.Candidate {
        FactExtraction.Candidate(content: content, quote: quote, area: area)
    }

    func testSameSourceQuoteIsWrittenOnce() async throws {
        let quote = "сервер на убунту"
        let candidate = FactExtraction.Candidate(
            content: "Сервер на Ubuntu", quote: quote, area: "fact",
            sourceClientID: "m1", quoteStart: 0, quoteEnd: quote.count,
            quoteHash: FactExtraction.hash(quote)
        )
        let first = await MemoryFactWriter().write(
            [candidate], memory: memory, embeddings: nil
        )
        let second = await MemoryFactWriter().write(
            [candidate], memory: memory, embeddings: nil
        )
        XCTAssertEqual(first.added, 1)
        XCTAssertEqual(second.added, 0)
        XCTAssertEqual(second.skipped, 1)
        let count = try await memory.count()
        XCTAssertEqual(count, 1)
        let stored = try await memory.list().first
        XCTAssertEqual(stored?.sourceClientID, "m1")
        XCTAssertEqual(stored?.trust, "extracted")
        XCTAssertEqual(stored?.meaningVerified, false)
    }

    func testNewFactIsAdded() async throws {
        let outcome = await MemoryFactWriter().write(
            [candidate("Сервер на Ubuntu 24.04", quote: "сервер на убунту 24.04")],
            memory: memory, embeddings: nil
        )
        XCTAssertEqual(outcome.added, 1)
        XCTAssertEqual(outcome.replaced, 0)
        let count = try await memory.count()
        XCTAssertEqual(count, 1)
    }

    func testDifferentServersMustNotSupersedeEachOther() async throws {
        let old = try await memory.add("Сервер alpha работает на Ubuntu 24.04", area: "fact")
        let outcome = await MemoryFactWriter().write(
            [candidate("Сервер beta работает на Ubuntu 24.04", quote: "beta на Ubuntu 24.04")],
            memory: memory, embeddings: nil
        )
        XCTAssertEqual(outcome.replaced, 0)
        let hits = try await memory.search("сервер ubuntu")
        XCTAssertTrue(hits.contains { $0.id == old.id })
        XCTAssertTrue(hits.contains { $0.content.contains("beta") })
    }

    func testChangedFactPreservesOldRecordWithoutExplicitIdentity() async throws {
        let old = try await memory.add("Сервер работает на Ubuntu 22.04", area: "fact")
        let outcome = await MemoryFactWriter().write(
            [candidate("Сервер работает на Ubuntu 24.04", quote: "сервер на 24.04")],
            memory: memory, embeddings: nil
        )
        XCTAssertEqual(outcome.replaced, 0)
        XCTAssertEqual(outcome.added, 1)

        let hits = try await memory.search("сервер ubuntu")
        XCTAssertTrue(hits.contains { $0.content.contains("24.04") })
        XCTAssertTrue(hits.contains { $0.id == old.id }, "похожесть не доказывает замену факта")

        let history = try await memory.item(id: old.id)
        XCTAssertEqual(history?.content, "Сервер работает на Ubuntu 22.04", "история остаётся")
    }

    func testExactRestatementIsSkipped() async throws {
        _ = try await memory.add("Сервер работает на Ubuntu 24.04", area: "fact")
        let outcome = await MemoryFactWriter().write(
            [candidate("Сервер работает на Ubuntu 24.04", quote: "сервер на 24.04")],
            memory: memory, embeddings: nil
        )
        XCTAssertEqual(outcome.skipped, 1)
        XCTAssertEqual(outcome.added, 0)
        XCTAssertEqual(outcome.replaced, 0)
    }

    func testDifferentAreasAreNotMerged() async throws {
        _ = try await memory.add("Сервер работает на Ubuntu 22.04", area: "fact")
        let outcome = await MemoryFactWriter().write(
            [candidate("Сервер работает на Ubuntu 22.04", quote: "сервер на 22.04", area: "decision")],
            memory: memory, embeddings: nil
        )
        XCTAssertEqual(outcome.added, 1)
        XCTAssertEqual(outcome.replaced, 0)
    }

    func testOutcomeAddsUp() async throws {
        _ = try await memory.add("Сервер работает на Ubuntu 22.04", area: "fact")
        let outcome = await MemoryFactWriter().write(
            [
                candidate("Сервер работает на Ubuntu 22.04", quote: "сервер на 22.04"),
                candidate("Почта живёт на Fastmail", quote: "почта на fastmail")
            ],
            memory: memory, embeddings: nil
        )
        XCTAssertEqual(
            outcome.added + outcome.replaced + outcome.skipped, 2,
            "каждый факт получает ровно один исход"
        )
    }
}
