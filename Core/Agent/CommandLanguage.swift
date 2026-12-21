import Foundation

/// F7: one-line command language for macros and replays. Pure parser with no AppKit or
/// shell access; every command becomes an ordinary `ToolCall` that goes through the
/// same interceptor chain as a model call.
enum CommandLanguage {
    static func parse(_ line: String) -> [ToolCall] {
        let lines = line.split(whereSeparator: \.isNewline)
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty }
        guard !lines.isEmpty else { return [] }
        var calls: [ToolCall] = []
        var counter = 0
        for part in lines {
            guard let parsed = parseLine(part, counter: &counter) else { return [] }
            calls.append(contentsOf: parsed)
        }
        return calls
    }

    private static func parseLine(_ line: String, counter: inout Int) -> [ToolCall]? {
        let pieces = line.split(maxSplits: 1, whereSeparator: \.isWhitespace)
        guard let command = pieces.first?.lowercased() else { return nil }
        let rest = pieces.count > 1
            ? pieces[1].trimmingCharacters(in: .whitespaces) : ""

        func make(_ name: String, _ args: [String: Any]) -> ToolCall? {
            counter += 1
            guard let data = try? JSONSerialization.data(
                withJSONObject: args, options: [.sortedKeys]
            ), let json = String(data: data, encoding: .utf8) else { return nil }
            return ToolCall(id: "cmd-\(counter)", name: name, arguments: json)
        }

        switch command {
        case "click", "dclick", "rclick", "move":
            guard let point = parsePoint(rest) else { return nil }
            let action: String
            switch command {
            case "dclick": action = "double_click"
            case "rclick": action = "right_click"
            default: action = command
            }
            return make("mouse", [
                "action": action, "x": number(point.0), "y": number(point.1)
            ]).map { [$0] }

        case "drag":
            let parts = rest.split(whereSeparator: \.isWhitespace).map(String.init)
            guard parts.count == 2, let from = parsePoint(parts[0]),
                  let to = parsePoint(parts[1]) else { return nil }
            return make("mouse", [
                "action": "drag", "x": number(from.0), "y": number(from.1),
                "to_x": number(to.0), "to_y": number(to.1)
            ]).map { [$0] }

        case "scroll":
            let parts = rest.split(whereSeparator: \.isWhitespace).map(String.init)
            guard parts.count == 2, let dx = parseNumber(parts[0]),
                  let dy = parseNumber(parts[1]) else { return nil }
            return make("mouse", ["action": "scroll", "dx": number(dx), "dy": number(dy)])
                .map { [$0] }

        case "type":
            guard let text = parseQuoted(rest) else { return nil }
            return make("keyboard", ["action": "type", "text": text]).map { [$0] }

        case "key":
            guard let parsed = parseKey(rest) else { return nil }
            var calls: [ToolCall] = []
            for _ in 0..<parsed.repeat {
                guard let call = make("keyboard", ["action": "combo", "combo": parsed.combo])
                else { return nil }
                calls.append(call)
            }
            return calls

        case "wait":
            guard let seconds = parseNumber(rest), seconds >= 0 else { return nil }
            return make("__wait", ["seconds": seconds]).map { [$0] }

        case "highlight":
            let parts = rest.split(separator: ",", omittingEmptySubsequences: false)
                .map { $0.trimmingCharacters(in: .whitespaces) }
            guard parts.count == 4,
                  let x = parseNumber(parts[0]), let y = parseNumber(parts[1]),
                  let w = parseNumber(parts[2]), let h = parseNumber(parts[3]),
                  w > 0, h > 0 else { return nil }
            return make("ui", [
                "action": "highlight", "x": number(x), "y": number(y),
                "w": number(w), "h": number(h)
            ]).map { [$0] }

        default:
            return nil
        }
    }

    private static func parsePoint(_ raw: String) -> (Double, Double)? {
        let parts = raw.split(separator: ",", omittingEmptySubsequences: false)
            .map { $0.trimmingCharacters(in: .whitespaces) }
        guard parts.count == 2, let x = parseNumber(parts[0]), let y = parseNumber(parts[1])
        else { return nil }
        return (x, y)
    }

    private static func parseNumber(_ raw: String) -> Double? {
        let trimmed = raw.trimmingCharacters(in: .whitespaces)
        guard !trimmed.isEmpty, let value = Double(trimmed), value.isFinite else { return nil }
        return value
    }

    private static func number(_ value: Double) -> Any {
        if value == value.rounded(), abs(value) < Double(Int.max) {
            return Int(value)
        }
        return value
    }

    /// Quoted string with `\"`, `\\` and `\n` escapes. Trailing junk after the closing
    /// quote makes the command invalid.
    private static func parseQuoted(_ raw: String) -> String? {
        guard raw.first == "\"", raw.count >= 2 else { return nil }
        var result = ""
        var escaped = false
        var closed = false
        let characters = Array(raw.dropFirst())
        for (index, character) in characters.enumerated() {
            if escaped {
                switch character {
                case "n": result.append("\n")
                case "\"": result.append("\"")
                case "\\": result.append("\\")
                default: return nil
                }
                escaped = false
                continue
            }
            if character == "\\" {
                escaped = true
            } else if character == "\"" {
                closed = true
                let tail = String(characters[(index + 1)...])
                guard tail.trimmingCharacters(in: .whitespaces).isEmpty else { return nil }
                break
            } else {
                result.append(character)
            }
        }
        return closed && !escaped ? result : nil
    }

    private static func parseKey(_ raw: String) -> (combo: String, repeat: Int)? {
        let parts = raw.split(whereSeparator: \.isWhitespace).map(String.init)
        switch parts.count {
        case 1:
            guard KeyComboParser.parse(parts[0]) != nil else { return nil }
            return (parts[0], 1)
        case 2:
            guard let first = parts[1].first, first == "x" || first == "X",
                  let count = Int(parts[1].dropFirst()), count > 0, count <= 100,
                  KeyComboParser.parse(parts[0]) != nil else { return nil }
            return (parts[0], count)
        default:
            return nil
        }
    }
}

/// F7: plays a parsed script through the registry (so every guard, dry-run and abort
/// token applies). Stops at the first failed tool call or abort signal.
enum ScriptExecutor {
    struct Outcome: Equatable, Sendable {
        let executed: Int
        let total: Int
        let aborted: Bool
        let failedTool: String?
        let outputs: [String]
    }

    static func run(
        _ calls: [ToolCall], registry: ToolRegistry, abort: AgentAbortSignal = .shared
    ) async -> Outcome {
        await run(calls, abort: abort) { call in
            await registry.execute(call)
        }
    }

    static func run(
        _ calls: [ToolCall], abort: AgentAbortSignal = .shared,
        execute: @Sendable (ToolCall) async -> ToolResult
    ) async -> Outcome {
        var executed = 0
        var outputs: [String] = []
        for call in calls {
            if abort.current != nil {
                return Outcome(
                    executed: executed, total: calls.count, aborted: true,
                    failedTool: nil, outputs: outputs
                )
            }
            if call.name == "__wait" {
                let args = ToolRegistry.decodeArguments(call.arguments) ?? [:]
                let seconds = (args["seconds"] as? Double) ?? Double(args["seconds"] as? Int ?? 0)
                do {
                    try await abort.sleep(seconds: max(0, seconds))
                } catch {
                    return Outcome(
                        executed: executed, total: calls.count, aborted: true,
                        failedTool: nil, outputs: outputs
                    )
                }
                executed += 1
                outputs.append("wait \(seconds)")
                continue
            }
            let result = await execute(call)
            outputs.append(result.output)
            executed += 1
            if result.isError {
                return Outcome(
                    executed: executed, total: calls.count, aborted: false,
                    failedTool: call.name, outputs: outputs
                )
            }
        }
        return Outcome(
            executed: executed, total: calls.count, aborted: abort.current != nil,
            failedTool: nil, outputs: outputs
        )
    }
}
