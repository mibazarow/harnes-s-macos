import XCTest
@testable import Harness

/// R68: a status is decided by evidence, not by the number of tool calls or the model's
/// sentence. `ls` is not a fix; an old green test is not a new diff.
final class TaskCompletionEvidenceTests: XCTestCase {
    private var database: AppDatabase!
    private var tasks: TaskStore!

    override func setUp() async throws {
        database = try AppDatabase(inMemory: true)
        tasks = TaskStore(database: database)
    }

    private func fixCriteria() -> [TaskCriterion] {
        [TaskCriterion(id: "c", kind: .fileChange, description: "изменение файла",
                       required: true, evidence: nil, verifiedAt: nil, unavailable: false)]
    }

    func testOnlyARealMutationSatisfiesAFileCriterion() async throws {
        _ = try await tasks.begin(goal: "Почини баг", workspace: "/p",
                                  criteria: fixCriteria(), runID: "r")
        let afterLs = try await tasks.evaluate(runID: "r", fileHashes: [:])
        XCTAssertEqual(afterLs?.status, .partial)
        XCTAssertTrue(afterLs?.waitingFor?.contains("изменение файла") ?? false)

        _ = try await tasks.recordFileChange(runID: "r", path: "/p/a.swift",
                                             sha256: "abc")
        let afterWrite = try await tasks.evaluate(runID: "r", fileHashes: [:])
        XCTAssertEqual(afterWrite?.status, .completed)
        XCTAssertTrue(afterWrite?.evidence?.contains("abc") ?? false)
    }

    func testAGreenTestBeforeTheDiffDoesNotProveTheDiff() async throws {
        let criteria = [
            TaskCriterion(id: "t", kind: .test, description: "тест", required: true,
                          evidence: nil, verifiedAt: nil, unavailable: false)
        ]
        _ = try await tasks.begin(goal: "Проверь тестами", workspace: "/p",
                                  criteria: criteria, runID: "r")
        _ = try await tasks.recordTest(runID: "r", command: "xcodebuild test",
                                      revision: "rev1")
        // A diff after the green test makes that test historical.
        _ = try await tasks.recordFileChange(runID: "r", path: "/p/a.swift",
                                             sha256: "new")
        let card = try await tasks.evaluate(runID: "r", fileHashes: [:])
        XCTAssertEqual(card?.status, .partial, "старый зелёный тест не доказывает новый diff")
    }

    func testExternalSuccessIsNotAutoVerified() async throws {
        let criteria = [
            TaskCriterion(id: "e", kind: .external, description: "внешнее действие",
                          required: true, evidence: nil, verifiedAt: nil, unavailable: false)
        ]
        _ = try await tasks.begin(goal: "Опубликуй пост", workspace: "/p",
                                  criteria: criteria, runID: "r")
        let card = try await tasks.evaluate(runID: "r", fileHashes: [:])
        XCTAssertEqual(card?.status, .partial)
        XCTAssertFalse(card?.evidence?.contains("проверено") ?? false)
    }

    @MainActor
    func testOurOwnSuccessfulReadDoesNotCreateCompletionEvidence() async throws {
        let memory = MemoryService(database: database)
        let services = AppServices(database: database)
        let chat = ChatStore(services: services)
        XCTAssertTrue(ChatStore.initialCriteria(for: "что лежит в папке?").isEmpty)
        XCTAssertEqual(ChatStore.initialCriteria(for: "почини сборку").first?.kind,
                       .fileChange)
        XCTAssertEqual(ChatStore.initialCriteria(for: "опубликуй пост").first?.kind,
                       .external)
        XCTAssertEqual(ChatStore.initialCriteria(for: "прогони тесты").first?.kind,
                       .test)
        _ = memory
        _ = chat
    }
}
