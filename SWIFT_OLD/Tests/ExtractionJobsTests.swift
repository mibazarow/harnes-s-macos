import XCTest
@testable import Harness

/// R59: a failed extraction leaves a repeatable job keyed by source ids; retry uses the
/// stored message text and a missing (deleted/cancelled) source is abandoned.
@MainActor
final class ExtractionJobsTests: XCTestCase {
    private var database: AppDatabase!
    private var services: AppServices!

    override func setUp() async throws {
        database = try AppDatabase(inMemory: true)
        services = AppServices(database: database)
    }

    func testQueueIsIdempotentAndCapped() async throws {
        let jobs = ExtractionJobs(database: database)
        try await jobs.enqueue(sourceIDs: ["m1", "m2"], error: "timeout")
        try await jobs.enqueue(sourceIDs: ["m2", "m1"], error: "timeout again")
        let pending = try await jobs.pending()
        XCTAssertEqual(pending.count, 1)
        XCTAssertEqual(pending.first?.sourceIDs, ["m1", "m2"])

        let job = try XCTUnwrap(pending.first)
        for _ in 0..<3 {
            let current = try await jobs.pending(limit: 1).first
            guard let current else { break }
            try await jobs.fail(current, error: "still failing")
        }
        let after = try await jobs.pending()
        XCTAssertTrue(after.isEmpty, "после трёх попыток работа помечается abandoned")
    }

    func testRetryUsesTheStoredMessageAndWritesProvenance() async throws {
        let message = try await services.history.upsert(.init(
            clientID: "src-1", role: .user,
            text: "Сервер живёт в Казани, запомни это",
            reasoning: nil, status: "complete", sequence: 1
        ))
        _ = message
        try await services.extractionJobs.enqueue(sourceIDs: ["src-1"], error: "boom")

        let server = try StubSSEServer(chunks: [
            #"{"choices":[{"delta":{"content":"[{\"content\":\"Сервер в Казани\",\"quote\":\"сервер живёт в казани\",\"area\":\"fact\"}]"}}]}"#,
            #"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#
        ])
        try server.start()
        defer { server.stop() }
        let provider = ProviderModel(
            id: "p", name: "stub", baseURL: server.baseURL, apiKey: "k",
            models: ["m"], defaultModel: "m", contextWindow: 128_000, isDefault: true
        )

        let recovered = await ExtractionRetry.run(
            services: services, provider: provider, model: "m"
        )
        XCTAssertEqual(recovered, 1)
        let left = try await services.extractionJobs.pending()
        XCTAssertTrue(left.isEmpty)
        let items = try await services.memory.list()
        let fact = try XCTUnwrap(items.first { $0.content.contains("Казани") })
        XCTAssertEqual(fact.sourceClientID, "src-1")
        XCTAssertFalse(fact.meaningVerified)
        XCTAssertEqual(fact.trust, "extracted")
    }

    func testMissingSourceIsAbandonedNotResurrected() async throws {
        try await services.extractionJobs.enqueue(sourceIDs: ["gone"], error: "boom")
        let server = try StubSSEServer(chunks: [
            #"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#
        ])
        try server.start()
        defer { server.stop() }
        let provider = ProviderModel(
            id: "p", name: "stub", baseURL: server.baseURL, apiKey: "k",
            models: ["m"], defaultModel: "m", contextWindow: 128_000, isDefault: true
        )
        _ = await ExtractionRetry.run(services: services, provider: provider, model: "m")
        let left = try await services.extractionJobs.pending()
        XCTAssertTrue(left.isEmpty)
    }
}
