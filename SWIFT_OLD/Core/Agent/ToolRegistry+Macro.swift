import Foundation

/// F7: a macro is a short script in the one-line command language, played back through
/// the registry. Every step is an ordinary `ToolCall`, so guards, dry-run, the trust
/// check and the abort token apply to it exactly as if the model had called the tool
/// itself — a macro has no shortcut around the chain.
extension ToolRegistry {
    /// A macro is for replays, not for a whole session. Twenty steps is already a long
    /// sequence of clicks and types; a script longer than this is a `bash` job.
    static let macroStepLimit = 20

    /// Output of the whole macro is what the model reads next. Long page text copied by
    /// the steps would otherwise push the script itself out of the window.
    static let macroOutputLimit = 4000

    func macroTool(_ args: [String: Any]) async -> ToolResult {
        let script = (args["script"] as? String) ?? ""
        guard !script.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return .fail(Self.macroHelp)
        }
        // The parser answers with an empty list for a broken script, which cannot be
        // turned back into the line the model has to fix. Parse line by line instead:
        // a rejection then names the line and quotes it.
        var calls: [ToolCall] = []
        var broken: (line: Int, text: String)?
        for (index, raw) in script.split(whereSeparator: \.isNewline).enumerated() {
            let line = raw.trimmingCharacters(in: .whitespaces)
            guard !line.isEmpty else { continue }
            let parsed = CommandLanguage.parse(line)
            if parsed.isEmpty {
                broken = (index + 1, line)
                break
            }
            calls += parsed
        }
        if let broken {
            return .fail(
                "Строка \(broken.line) не разобрана: «\(broken.text)». \(Self.macroHelp)"
            )
        }
        guard !calls.isEmpty else { return .fail(Self.macroHelp) }
        guard calls.count <= Self.macroStepLimit else {
            return .fail(
                "В скрипте \(calls.count) шагов, максимум \(Self.macroStepLimit). "
                    + "Длинную последовательность раздели на несколько вызовов."
            )
        }
        let outcome = await ScriptExecutor.run(calls, registry: self)

        var head = outcome.aborted
            ? "Прервано: выполнено \(outcome.executed) из \(outcome.total)."
            : "Выполнено \(outcome.executed) из \(outcome.total)."
        if let failed = outcome.failedTool {
            head += " Остановился на шаге \(outcome.executed) (\(failed))."
        }
        let steps = outcome.outputs.enumerated().map { index, output in
            "\(index + 1). \(output)"
        }
        let body = Self.boundedMacroOutput(steps)
        return outcome.failedTool == nil || outcome.aborted
            ? .ok(head + (body.isEmpty ? "" : "\n" + body))
            : .fail(head + (body.isEmpty ? "" : "\n" + body))
    }

    /// Keeps the tail of the output: the last step is the one that explains a failure.
    static func boundedMacroOutput(_ steps: [String]) -> String {
        var kept: [String] = []
        var length = 0
        for step in steps.reversed() {
            if length + step.count > macroOutputLimit, !kept.isEmpty { break }
            kept.insert(step, at: 0)
            length += step.count + 1
        }
        let hidden = steps.count - kept.count
        let text = kept.joined(separator: "\n")
        return hidden > 0
            ? "… пропущено первых шагов: \(hidden)\n" + text
            : text
    }

    static let macroHelp =
        "Строки по одной: click X,Y | dclick X,Y | rclick X,Y | move X,Y | "
        + "drag X1,Y1 X2,Y2 | scroll DX DY | type \"текст\" | key combo [xN] | wait 0.5 | "
        + "highlight X,Y,W,H."
}
