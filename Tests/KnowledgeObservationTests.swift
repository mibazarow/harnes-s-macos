import XCTest
@testable import Harness

/// R72: a source is an observation with a date; fetching is not publishing; revisions
/// preserve the previous proof.
final class KnowledgeObservationTests: XCTestCase {
    private var database: AppDatabase!
    private var store: KnowledgeStore!

    override func setUp() async throws {
        database = try AppDatabase(inMemory: true)
        store = KnowledgeStore(database: database)
    }

    func testFetchTimeIsNotPublicationAndMissingDateStaysMissing() {
        let withDate = WebMetadata.parse(
            html: "<title>Тариф</title><meta property=\"article:published_time\" content=\"2026-01-02\">",
            finalURL: "https://example.com/a"
        )
        XCTAssertEqual(withDate.title, "Тариф")
        XCTAssertEqual(withDate.publishedAt, "2026-01-02")

        let missing = WebMetadata.parse(html: "<title>Без даты</title>", finalURL: nil)
        XCTAssertNil(missing.publishedAt, "дату публикации нельзя выдумывать")
    }

    func testFreshnessUsesTheKindTTL() async throws {
        let old = Date().addingTimeInterval(-10 * 3_600)
        let price = try await store.save(
            query: "тариф", kind: .price, statement: "Тариф 10 долларов",
            url: "https://example.com/price", finalURL: nil, title: "Цена",
            publishedAt: nil, quote: "10 долларов", textHash: "h1",
            scope: "user", workspaceRoot: nil, now: old
        )
        XCTAssertFalse(price.isFresh(), "цена старше 6 часов — stale")
        let api = try await store.save(
            query: "api", kind: .api, statement: "API v2",
            url: "https://example.com/api", finalURL: nil, title: "API",
            publishedAt: nil, quote: "v2", textHash: "h2",
            scope: "user", workspaceRoot: nil, now: old
        )
        XCTAssertTrue(api.isFresh(), "api живёт 7 дней")
    }

    func testNewSourceRevisionKeepsThePreviousProof() async throws {
        let first = try await store.save(
            query: "версия", kind: .version, statement: "Версия 1",
            url: "https://example.com/v", finalURL: nil, title: "v",
            publishedAt: nil, quote: "1", textHash: "hash-1",
            scope: "user", workspaceRoot: nil
        )
        let second = try await store.save(
            query: "версия", kind: .version, statement: "Версия 2",
            url: "https://example.com/v", finalURL: nil, title: "v",
            publishedAt: nil, quote: "2", textHash: "hash-2",
            scope: "user", workspaceRoot: nil
        )
        XCTAssertEqual(second.revisionOf, first.id)
        let all = try await store.lookup(url: "https://example.com/v")
        XCTAssertEqual(all.count, 2, "обновление не стирает прежнее наблюдение")

        let duplicate = try await store.save(
            query: nil, kind: .version, statement: "Версия 2",
            url: "https://example.com/v", finalURL: nil, title: "v",
            publishedAt: nil, quote: "2", textHash: "hash-2",
            scope: "user", workspaceRoot: nil
        )
        XCTAssertEqual(duplicate.id, second.id, "тот же документ не создаёт ревизию")
    }

    func testConflictingSourcesAreBothReturned() async throws {
        _ = try await store.save(
            query: "цена", kind: .price, statement: "Цена 10",
            url: "https://a.example", finalURL: nil, title: "A", publishedAt: nil,
            quote: "10", textHash: "a", scope: "user", workspaceRoot: nil
        )
        _ = try await store.save(
            query: "цена", kind: .price, statement: "Цена 12",
            url: "https://b.example", finalURL: nil, title: "B", publishedAt: nil,
            quote: "12", textHash: "b", scope: "user", workspaceRoot: nil
        )
        let items = try await store.lookup(query: "цена")
        XCTAssertEqual(Set(items.map(\.url)), ["https://a.example", "https://b.example"])
    }

    func testKnowledgeLookupToolShowsFreshnessAndMissingDate() async throws {
        _ = try await store.save(
            query: "тариф", kind: .price, statement: "Тариф 10",
            url: "https://example.com/p", finalURL: nil, title: "p",
            publishedAt: nil, quote: "10", textHash: "p",
            scope: "user", workspaceRoot: nil,
            now: Date().addingTimeInterval(-10 * 3_600)
        )
        let registry = ToolRegistry(
            workspace: URL(fileURLWithPath: NSTemporaryDirectory()),
            memory: nil, embeddings: nil, secrets: nil, skills: nil, mcp: nil,
            knowledge: store
        )
        let result = await registry.execute(ToolCall(
            id: "1", name: "knowledge_lookup", arguments: #"{"query":"тариф"}"#
        ))
        XCTAssertFalse(result.isError, result.output)
        XCTAssertTrue(result.output.contains("устарело"), result.output)
        XCTAssertTrue(result.output.contains("publishedAt не указана"), result.output)
    }
}
