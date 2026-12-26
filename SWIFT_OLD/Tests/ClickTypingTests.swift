import XCTest
@testable import Harness

/// F6: a click verdict never authorizes typing. After an approved click, typing needs
/// its own verdict or `confirm: true`.
final class ClickTypingTests: XCTestCase {
    private actor StubAsker: TrustAsking {
        private let answer: TrustAnswer?
        private var seen = 0
        init(_ answer: TrustAnswer?) { self.answer = answer }
        func ask(_ request: TrustCheckRequest) async throws -> TrustAnswer? {
            seen += 1
            return answer
        }
        func calls() -> Int { seen }
    }

    private let candidates = [
        TrustCandidate(id: "current", text: "Введи текст в поле и нажми кнопку.")
    ]

    private var context: ToolCallContext {
        ToolCallContext(workspace: URL(fileURLWithPath: "/tmp/work"), readOnly: false)
    }

    private func gate(_ session: TrustCheckSession, _ asker: StubAsker) -> TrustCheckInterceptor {
        TrustCheckInterceptor(
            session: session, candidates: candidates, instructions: [], asker: asker
        )
    }

    private func call(_ tool: String, _ json: String) -> ToolCall {
        ToolCall(id: "1", name: tool, arguments: json)
    }

    func testClickThenTypingIsBlockedWithoutConfirmAndAllowedWithConfirm() async throws {
        let session = TrustCheckSession()
        session.beginTurn()
        let asker = StubAsker(.no)
        let interceptor = gate(session, asker)

        let click = try await interceptor.beforeCall(
            call("mouse", #"{"action":"click","x":100,"y":200}"#), context: context
        )
        XCTAssertEqual(click, .pass)
        XCTAssertEqual(session.lastApprovedKind, "click")

        let blocked = try await interceptor.beforeCall(
            call("keyboard", #"{"action":"type","text":"hello"}"#), context: context
        )
        guard case .deny(let reason, _) = blocked else {
            return XCTFail("печать после одобренного клика без подтверждения должна быть отклонена")
        }
        XCTAssertTrue(reason.contains("клик не разрешает печать"), reason)
        XCTAssertTrue(reason.contains("click→typing blocked"), reason)

        let confirmed = try await interceptor.beforeCall(
            call("keyboard", #"{"action":"type","text":"hello","confirm":true}"#),
            context: context
        )
        XCTAssertEqual(confirmed, .pass, "confirm: true — обычная последовательность не ломается")
        XCTAssertEqual(session.lastApprovedKind, "typing")
    }

    func testTypingGetsItsOwnVerdictWhenCoveredByUserWords() async throws {
        let session = TrustCheckSession()
        session.beginTurn()
        let asker = StubAsker(.yes(sourceID: "current", quote: "Введи текст в поле"))
        let interceptor = gate(session, asker)
        _ = try await interceptor.beforeCall(
            call("ui", #"{"action":"click","path":[0]}"#), context: context
        )
        let verdict = try await interceptor.beforeCall(
            call("ui", #"{"action":"set_value","path":[1],"value":"hello"}"#),
            context: context
        )
        XCTAssertEqual(verdict, .pass)
        let calls = await asker.calls()
        XCTAssertEqual(calls, 1, "собственный вердикт запрошен")
    }

    func testOrdinaryTypingWithoutAClickStillPassesWithoutAsking() async throws {
        let session = TrustCheckSession()
        session.beginTurn()
        let asker = StubAsker(.no)
        let interceptor = gate(session, asker)
        let verdict = try await interceptor.beforeCall(
            call("keyboard", #"{"action":"type","text":"hello"}"#), context: context
        )
        XCTAssertEqual(verdict, .pass)
        let calls = await asker.calls()
        XCTAssertEqual(calls, 0)
    }

    func testNeverByInertiaListIsExplicit() {
        XCTAssertEqual(TrustPolicy.neverByInertia, [
            "отправка сообщения", "оплата", "публикация", "выдача доступа"
        ])
    }
}
