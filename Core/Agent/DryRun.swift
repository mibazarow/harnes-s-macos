import Foundation

/// F4: dry-run for mouse/keyboard/UI actions. The model sees what would have happened
/// and no CGEvent is posted. Independent of `readOnly`: plan mode blocks mutations,
/// dry-run only shows GUI input, and either can be on without the other.
enum DryRun {
    static let tools: Set<String> = ["mouse", "keyboard", "ui"]
    static let uiActions: Set<String> = ["click", "type", "press", "set_value", "menu_click"]

    static func applies(tool: String, args: [String: Any]) -> Bool {
        guard tools.contains(tool) else { return false }
        if tool == "ui" {
            let action = (args["action"] as? String)?.lowercased() ?? ""
            return uiActions.contains(action)
        }
        return true
    }

    static func applies(call: ToolCall) -> Bool {
        let args = ToolRegistry.decodeArguments(call.arguments) ?? [:]
        return applies(tool: call.name, args: args)
    }

    /// Human-readable "был бы: ..." description. Typed text is never included, only its
    /// length; values are described the same way.
    static func describe(call: ToolCall) -> String? {
        let args = ToolRegistry.decodeArguments(call.arguments) ?? [:]
        guard applies(tool: call.name, args: args) else { return nil }
        let action = (args["action"] as? String)?.lowercased() ?? ""
        var line: String
        switch call.name {
        case "mouse":
            let x = ToolRegistry.int(args, "x").map(String.init) ?? "?"
            let y = ToolRegistry.int(args, "y").map(String.init) ?? "?"
            switch action {
            case "drag":
                let toX = ToolRegistry.int(args, "to_x").map(String.init) ?? "?"
                let toY = ToolRegistry.int(args, "to_y").map(String.init) ?? "?"
                line = "mouse drag \(x),\(y) → \(toX),\(toY)"
            case "scroll":
                let dx = ToolRegistry.int(args, "dx") ?? 0
                let dy = ToolRegistry.int(args, "dy") ?? 0
                line = "mouse scroll dx=\(dx) dy=\(dy)"
            default:
                line = "mouse \(action) \(x),\(y)"
            }
        case "keyboard":
            switch action {
            case "type":
                let length = (args["text"] as? String)?.count ?? 0
                line = "keyboard type (\(length) символов)"
            case "key":
                line = "keyboard key \((args["key"] as? String) ?? "?")"
            default:
                line = "keyboard combo \((args["combo"] as? String) ?? "?")"
            }
        case "ui":
            switch action {
            case "menu_click":
                let titles = (args["path_titles"] as? [String]) ?? []
                line = "ui menu_click \(titles.joined(separator: " > "))"
            case "set_value":
                let length = (args["value"] as? String)?.count ?? 0
                line = "ui set_value \(pathText(args)) (\(length) символов)"
            case "type":
                let length = (args["text"] as? String)?.count ?? 0
                let path = pathText(args)
                line = "ui type\(path.isEmpty ? "" : " \(path)") (\(length) символов)"
            case "click":
                line = "ui click \(pathText(args))"
            default:
                line = "ui \(action) \(pathText(args))"
            }
        default:
            return nil
        }
        if let label = args["label"] as? String, !label.isEmpty {
            line += " (кнопка «\(label)»)"
        }
        return "был бы: " + line
    }

    private static func pathText(_ args: [String: Any]) -> String {
        if let path = ToolRegistry.path(args) {
            return "path=\(path.description)"
        }
        if let image = args["image"] as? String {
            return "image=\(image)"
        }
        if let x = ToolRegistry.int(args, "x"), let y = ToolRegistry.int(args, "y") {
            return "\(x),\(y)"
        }
        return "?"
    }

    static func anyDescription(call: ToolCall) -> String {
        describe(call: call) ?? "был бы: \(call.name)"
    }

    static func numberedPlan(_ calls: [ToolCall]) -> String? {
        guard calls.count > 1, calls.contains(where: applies(call:)) else { return nil }
        return calls.enumerated().map { index, call in
            "\(index + 1). \(anyDescription(call: call))"
        }.joined(separator: "\n")
    }
}

/// Rewrites GUI calls into the internal plan tool while dry-run is on. The rewrite still
/// passes through the rest of the interceptor chain, but it never reaches a tool that
/// posts input.
struct DryRunInterceptor: ToolInterceptor {
    let name = "dry_run_gui"
    let isEnabled: @Sendable () -> Bool

    init(enabled: @escaping @Sendable () -> Bool) {
        self.isEnabled = enabled
    }

    init(enabled: Bool) {
        self.isEnabled = { enabled }
    }

    func beforeCall(_ call: ToolCall, context: ToolCallContext) async throws -> GuardVerdict {
        guard isEnabled(), let description = DryRun.describe(call: call) else { return .pass }
        let payload: [String: Any] = ["plan": description]
        guard let data = try? JSONSerialization.data(withJSONObject: payload, options: [.sortedKeys]),
              let arguments = String(data: data, encoding: .utf8) else { return .pass }
        return .rewrite(ToolCall(
            id: call.id, name: ToolRegistry.dryRunToolName, arguments: arguments
        ))
    }
}
