import XCTest
@testable import Harness

/// F7: one-line macro language parsing and execution through the same registry.
final class CommandLanguageTests: XCTestCase {
    private func args(_ call: ToolCall) -> [String: Any] {
        ToolRegistry.decodeArguments(call.arguments) ?? [:]
    }

    func testValidCommandsParseIntoOrdinaryToolCalls() throws {
        let click = try XCTUnwrap(CommandLanguage.parse("click 640,400").first)
        XCTAssertEqual(click.name, "mouse")
        XCTAssertEqual(args(click)["action"] as? String, "click")
        XCTAssertEqual(args(click)["x"] as? Int, 640)
        XCTAssertEqual(args(click)["y"] as? Int, 400)

        let dclick = try XCTUnwrap(CommandLanguage.parse("dclick -10,20").first)
        XCTAssertEqual(args(dclick)["action"] as? String, "double_click")
        XCTAssertEqual(args(dclick)["x"] as? Int, -10)

        let fractional = try XCTUnwrap(CommandLanguage.parse("rclick 1.5,2.5").first)
        XCTAssertEqual(args(fractional)["action"] as? String, "right_click")
        XCTAssertEqual(args(fractional)["x"] as? Double ?? 0, 1.5, accuracy: 0.001)

        let move = try XCTUnwrap(CommandLanguage.parse("move 0,-5").first)
        XCTAssertEqual(args(move)["action"] as? String, "move")
        XCTAssertEqual(args(move)["y"] as? Int, -5)

        let drag = try XCTUnwrap(CommandLanguage.parse("drag 10,20 30,40").first)
        XCTAssertEqual(args(drag)["action"] as? String, "drag")
        XCTAssertEqual(args(drag)["to_x"] as? Int, 30)
        XCTAssertEqual(args(drag)["to_y"] as? Int, 40)

        let scroll = try XCTUnwrap(CommandLanguage.parse("scroll -3 5").first)
        XCTAssertEqual(args(scroll)["action"] as? String, "scroll")
        XCTAssertEqual(args(scroll)["dx"] as? Int, -3)
        XCTAssertEqual(args(scroll)["dy"] as? Int, 5)

        let typed = try XCTUnwrap(CommandLanguage.parse(#"type "привет \"мир\"\n""#).first)
        XCTAssertEqual(typed.name, "keyboard")
        XCTAssertEqual(args(typed)["text"] as? String, "привет \"мир\"\n")

        let key = try XCTUnwrap(CommandLanguage.parse("key cmd+shift+z").first)
        XCTAssertEqual(key.name, "keyboard")
        XCTAssertEqual(args(key)["combo"] as? String, "cmd+shift+z")

        let repeated = CommandLanguage.parse("key cmd+shift+z x3")
        XCTAssertEqual(repeated.count, 3)
        XCTAssertTrue(repeated.allSatisfy { args($0)["combo"] as? String == "cmd+shift+z" })

        let wait = try XCTUnwrap(CommandLanguage.parse("wait 0.5").first)
        XCTAssertEqual(wait.name, "__wait")
        XCTAssertEqual(args(wait)["seconds"] as? Double ?? 0, 0.5, accuracy: 0.0001)

        let highlight = try XCTUnwrap(CommandLanguage.parse("highlight 1,2,30,40").first)
        XCTAssertEqual(highlight.name, "ui")
        XCTAssertEqual(args(highlight)["action"] as? String, "highlight")
        XCTAssertEqual(args(highlight)["w"] as? Int, 30)
        XCTAssertEqual(args(highlight)["h"] as? Int, 40)
    }

    func testInvalidCommandsReturnEmpty() {
        let invalid = [
            "", "click 1", "click 1,", "click ,2", "type hello", "type \"unterminated",
            "type \"a\" trailing", "key hyper+z", "key cmd+a x0", "wait -1", "wait inf",
            "highlight 1,2,0,4", "bogus 1,2", "drag 1,2"
        ]
        for line in invalid {
            XCTAssertTrue(CommandLanguage.parse(line).isEmpty, "должно быть невалидно: \(line)")
        }
    }

    func testMultilineScriptParsesAllLines() {
        let script = """
        click 10,20
        wait 0.25
        type "ok"
        """
        let calls = CommandLanguage.parse(script)
        XCTAssertEqual(calls.map(\.name), ["mouse", "__wait", "keyboard"])
    }

    func testScriptExecutorWithDryRunReturnsPlanAndNoEvents() async {
        let calls = CommandLanguage.parse("""
        click 10,20
        type "секрет"
        """)
        let registry = ToolRegistry(
            workspace: URL(fileURLWithPath: NSTemporaryDirectory()),
            memory: nil, embeddings: nil, secrets: nil, skills: nil, mcp: nil,
            interceptors: ToolInterceptorChain([DryRunInterceptor(enabled: true)])
        )
        let before = InputObserver.shared.count
        let outcome = await ScriptExecutor.run(calls, registry: registry)
        XCTAssertEqual(outcome.executed, 2)
        XCTAssertNil(outcome.failedTool)
        XCTAssertTrue(outcome.outputs.joined().contains("был бы:"), outcome.outputs.joined())
        XCTAssertFalse(outcome.outputs.joined().contains("секрет"))
        XCTAssertEqual(InputObserver.shared.count, before)
    }

    // MARK: - F7: the `macro` tool

    private func macroRegistry(dryRun: Bool = true) -> ToolRegistry {
        ToolRegistry(
            workspace: URL(fileURLWithPath: NSTemporaryDirectory()),
            memory: nil, embeddings: nil, secrets: nil, skills: nil, mcp: nil,
            interceptors: ToolInterceptorChain([DryRunInterceptor(enabled: dryRun)])
        )
    }

    func testMacroToolIsRegisteredAndMutating() throws {
        let definition = try XCTUnwrap(ToolRegistry.definitions.first { $0.name == "macro" })
        XCTAssertEqual(definition.exposure, .deferred)
        let properties = definition.parameters["properties"]?.value as? [String: Any]
        XCTAssertNotNil(properties?["script"])
        XCTAssertTrue(ToolRegistry.mutatingTools.contains("macro"))
    }

    func testMacroToolPlaysEveryStepThroughTheChain() async {
        let registry = macroRegistry()
        let result = await registry.execute(ToolCall(
            id: "m1", name: "macro",
            arguments: #"{"script":"click 10,20\nwait 0.01\ntype \"секрет\""}"#
        ))
        XCTAssertFalse(result.isError, result.output)
        XCTAssertTrue(result.output.contains("Выполнено 3 из 3"), result.output)
        XCTAssertTrue(result.output.contains("был бы:"), result.output)
        XCTAssertFalse(result.output.contains("секрет"), result.output)
    }

    func testMacroToolNamesTheBrokenLine() async {
        let registry = macroRegistry()
        let result = await registry.execute(ToolCall(
            id: "m2", name: "macro",
            arguments: #"{"script":"click 10,20\nclick 1\nkey return"}"#
        ))
        XCTAssertTrue(result.isError)
        XCTAssertTrue(result.output.contains("Строка 2"), result.output)
        XCTAssertTrue(result.output.contains("click 1"), result.output)
    }

    func testMacroToolRefusesEmptyAndOverlongScripts() async {
        let registry = macroRegistry()
        let empty = await registry.execute(ToolCall(
            id: "m3", name: "macro", arguments: #"{"script":"   "}"#
        ))
        XCTAssertTrue(empty.isError)
        XCTAssertTrue(empty.output.contains("click"), empty.output)

        let lines = Array(repeating: "move 1,1", count: ToolRegistry.macroStepLimit + 1)
            .joined(separator: "\n")
        let payload = try? JSONSerialization.data(withJSONObject: ["script": lines])
        let long = await registry.execute(ToolCall(
            id: "m4", name: "macro",
            arguments: String(data: payload ?? Data(), encoding: .utf8) ?? "{}"
        ))
        XCTAssertTrue(long.isError)
        XCTAssertTrue(long.output.contains("\(ToolRegistry.macroStepLimit)"), long.output)
    }

    func testMacroToolStopsAtTheAbortToken() async {
        let abort = AgentAbortSignal()
        abort.abort("стоп")
        let registry = ToolRegistry(
            workspace: URL(fileURLWithPath: NSTemporaryDirectory()),
            memory: nil, embeddings: nil, secrets: nil, skills: nil, mcp: nil,
            cancel: abort
        )
        let result = await registry.execute(ToolCall(
            id: "m5", name: "macro", arguments: #"{"script":"click 1,1\nclick 2,2"}"#
        ))
        XCTAssertTrue(result.isError)
        XCTAssertTrue(result.output.contains("аварийная остановка") || result.output.contains("стоп"),
                      result.output)
    }

    func testBoundedMacroOutputKeepsTheTail() {
        let steps = (1...50).map { "\($0). шаг " + String(repeating: "х", count: 200) }
        let text = ToolRegistry.boundedMacroOutput(steps)
        XCTAssertLessThanOrEqual(text.count, ToolRegistry.macroOutputLimit + 120)
        XCTAssertTrue(text.contains("50. шаг"), "последний шаг должен остаться")
        XCTAssertTrue(text.contains("пропущено первых шагов:"), text.prefix(80).description)
        XCTAssertEqual(ToolRegistry.boundedMacroOutput(["1. один"]), "1. один")
    }

    actor Recorder {
        private(set) var seen: [String] = []
        func note(_ name: String) { seen.append(name) }
    }

    func testScriptExecutorStopsAtFirstErrorAndOnAbort() async {
        let calls = CommandLanguage.parse("""
        click 1,1
        key return
        move 2,2
        """)
        let recorder = Recorder()
        let outcome = await ScriptExecutor.run(calls, abort: AgentAbortSignal()) { call in
            await recorder.note(call.name)
            if call.name == "keyboard" { return .fail("нельзя") }
            return .ok("ок")
        }
        XCTAssertEqual(outcome.executed, 2)
        XCTAssertEqual(outcome.failedTool, "keyboard")
        let seen = await recorder.seen
        XCTAssertEqual(seen, ["mouse", "keyboard"])

        let abort = AgentAbortSignal()
        abort.abort("стоп")
        let stopped = await ScriptExecutor.run(calls, abort: abort) { _ in .ok("не должно") }
        XCTAssertTrue(stopped.aborted)
        XCTAssertEqual(stopped.executed, 0)
    }
}
