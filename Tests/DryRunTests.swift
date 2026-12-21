import XCTest
@testable import Harness

/// F4: dry run rewrites GUI calls into a plan; no input event leaves the process.
final class DryRunTests: XCTestCase {
    private func call(_ tool: String, _ json: String) -> ToolCall {
        ToolCall(id: "1", name: tool, arguments: json)
    }

    private var context: ToolCallContext {
        ToolCallContext(workspace: URL(fileURLWithPath: "/tmp"), readOnly: false)
    }

    private func registry(enabled: Bool) -> ToolRegistry {
        ToolRegistry(
            workspace: URL(fileURLWithPath: NSTemporaryDirectory()),
            memory: nil, embeddings: nil, secrets: nil, skills: nil, mcp: nil,
            interceptors: ToolInterceptorChain([DryRunInterceptor(enabled: enabled)])
        )
    }

    func testRewriteForEveryGUIAction() async throws {
        let interceptor = DryRunInterceptor(enabled: true)
        let samples: [(ToolCall, String)] = [
            (call("mouse", #"{"action":"click","x":812,"y":344,"label":"Сохранить"}"#), "mouse click 812,344"),
            (call("mouse", #"{"action":"drag","x":1,"y":2,"to_x":3,"to_y":4}"#), "mouse drag 1,2"),
            (call("keyboard", #"{"action":"type","text":"секретный-текст"}"#), "keyboard type"),
            (call("keyboard", #"{"action":"combo","combo":"cmd+s"}"#), "keyboard combo cmd+s"),
            (call("ui", #"{"action":"click","path":[0,1]}"#), "ui click"),
            (call("ui", #"{"action":"set_value","path":[0],"value":"тайна"}"#), "ui set_value"),
            (call("ui", #"{"action":"press","path":[2]}"#), "ui press"),
            (call("ui", #"{"action":"menu_click","path_titles":["File","Save"]}"#), "ui menu_click File > Save")
        ]
        for (input, fragment) in samples {
            let verdict = try await interceptor.beforeCall(input, context: context)
            guard case .rewrite(let rewritten) = verdict else {
                XCTFail("ожидался rewrite для \(input.name) \(input.arguments)")
                continue
            }
            XCTAssertEqual(rewritten.name, ToolRegistry.dryRunToolName)
            let args = ToolRegistry.decodeArguments(rewritten.arguments) ?? [:]
            let plan = try XCTUnwrap(args["plan"] as? String)
            XCTAssertTrue(plan.hasPrefix("был бы: "), plan)
            XCTAssertTrue(plan.contains(fragment), plan)
            XCTAssertFalse(plan.contains("секретный-текст"), plan)
            XCTAssertFalse(plan.contains("тайна"), plan)
        }
    }

    func testDisabledInterceptorPassesThrough() async throws {
        let interceptor = DryRunInterceptor(enabled: false)
        let verdict = try await interceptor.beforeCall(
            call("mouse", #"{"action":"click","x":1,"y":2}"#), context: context
        )
        XCTAssertEqual(verdict, .pass)
    }

    func testDryRunPostsNoEventAndReturnsThePlan() async {
        let tools = registry(enabled: true)
        let before = InputObserver.shared.count
        let result = await tools.execute(
            call("mouse", #"{"action":"click","x":812,"y":344,"label":"Сохранить"}"#)
        )
        XCTAssertFalse(result.isError, result.output)
        XCTAssertTrue(result.output.contains("был бы: mouse click 812,344"), result.output)
        XCTAssertTrue(result.output.contains("Сохранить"), result.output)
        XCTAssertEqual(InputObserver.shared.count, before, "ни одного CGEvent не отправлено")
    }

    func testSeveralCallsInOneStepBecomeNumberedPlanAndNoneRuns() async {
        let tools = registry(enabled: true)
        let calls = [
            call("mouse", #"{"action":"click","x":10,"y":20}"#),
            call("keyboard", #"{"action":"type","text":"пароль"}"#)
        ]
        let before = InputObserver.shared.count
        let results = await AgentLoop.runCalls(calls, registry: tools)
        let output = results.compactMap(\.?.output).joined(separator: "\n")
        XCTAssertTrue(output.contains("1. был бы: mouse click 10,20"), output)
        XCTAssertTrue(output.contains("2. был бы: keyboard type"), output)
        XCTAssertFalse(output.contains("пароль"), output)
        XCTAssertEqual(InputObserver.shared.count, before)
    }

    func testFlagIsIndependentFromPlanMode() {
        let tools = registry(enabled: true)
        XCTAssertFalse(tools.readOnly, "dry run — отдельная настройка, не режим плана")
    }
}
