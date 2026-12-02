import XCTest
@testable import Harness

/// R65: one envelope before every LLM call. A request known to overflow is not sent.
final class RequestBudgetTests: XCTestCase {
    private func provider(window: Int) -> ProviderModel {
        ProviderModel(
            id: "p", name: "p", baseURL: "http://127.0.0.1:9", apiKey: "",
            models: ["m"], defaultModel: "m", contextWindow: window, isDefault: true
        )
    }

    func testSmallRequestPassesAndLargeRequestIsRejected() throws {
        let small = [ProviderMessage(role: .system, content: "короткая инструкция")]
        XCTAssertNoThrow(try RequestBudget.check(
            messages: small, schemas: [], provider: provider(window: 8_000), stage: "test"
        ))

        let large = [ProviderMessage(role: .system,
                                     content: String(repeating: "слово ", count: 20_000))]
        XCTAssertThrowsError(try RequestBudget.check(
            messages: large, schemas: [], provider: provider(window: 8_000), stage: "test"
        )) { error in
            guard case RequestBudgetError.overflow(let stage, let estimated, let limit) = error
            else { return XCTFail("\(error)") }
            XCTAssertEqual(stage, "test")
            XCTAssertGreaterThan(estimated, limit)
        }
    }

    func testToolCatalogIsPartOfTheEnvelope() {
        let schemas = (0..<50).map { index in
            ProviderToolSchema(
                name: "tool_\(index)",
                description: String(repeating: "описание ", count: 40),
                parameters: ["type": AnySendable("object")]
            )
        }
        let messages = [ProviderMessage(role: .system, content: "s")]
        let without = AgentLoop.estimateTokens(messages: messages, schemas: [])
        let with = AgentLoop.estimateTokens(messages: messages, schemas: schemas)
        XCTAssertGreaterThan(with, without + 1_000, "каталог инструментов входит в оценку")
    }

    func testAgentLoopRefusesAnOversizedRequestBeforeTheNetwork() async {
        let tools = ToolRegistry(
            workspace: URL(fileURLWithPath: NSTemporaryDirectory()),
            memory: nil, embeddings: nil, secrets: nil, skills: nil, mcp: nil
        )
        let loop = AgentLoop(provider: provider(window: 8_000), model: "m", registry: tools)
        let history = [ProviderMessage(role: .user,
                                       content: String(repeating: "слово ", count: 30_000))]
        do {
            for try await _ in loop.run(history: history) {}
            XCTFail("oversized запрос не должен уйти провайдеру")
        } catch let error as RequestBudgetError {
            guard case .overflow(let stage, _, _) = error else { return XCTFail("\(error)") }
            XCTAssertTrue(stage.hasPrefix("step"), stage)
        } catch {
            XCTFail("ожидался overflow до сети, а не \(error)")
        }
    }

    func testCompactionAndExtractionUseTheSameLimit() {
        let huge = String(repeating: "слово ", count: 30_000)
        XCTAssertThrowsError(try RequestBudget.check(
            prompt: huge, provider: provider(window: 8_000), stage: "compaction"
        ))
        XCTAssertThrowsError(try RequestBudget.check(
            prompt: huge, provider: provider(window: 8_000), stage: "extraction"
        ))
    }
}
