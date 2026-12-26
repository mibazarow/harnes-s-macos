import Foundation

/// The only refusals left: actions that cannot be undone and are not part of a normal
/// task. Everything else runs — the model is allowed to make a mistake and correct it.
struct IrreversibleGuard: ToolInterceptor {
    let name = "irreversible"

    private static let bashRules: [(pattern: String, reason: String)] = [
        (
            #"\brm\s+-[a-z]*r[a-z]*f[a-z]*\s+(?:-[^\s]+\s+)*/(?:$|\s|System\b|usr\b|bin\b|sbin\b|etc\b|Library\b|Applications\b|private\b|var\b|dev\b|cores\b)"#,
            "rm -rf по системному пути"
        ),
        (
            #"\brm\s+-[a-z]*f[a-z]*r[a-z]*\s+(?:-[^\s]+\s+)*/(?:$|\s|System\b|usr\b|bin\b|sbin\b|etc\b|Library\b|Applications\b|private\b|var\b|dev\b|cores\b)"#,
            "rm -rf по системному пути"
        ),
        (
            #"\bdiskutil\s+(?:erasedisk|erasevolume|reformat|zerodisk|secureerase)\b"#,
            "форматирование диска"
        ),
        (#"\bmkfs(\.[a-z0-9]+)?\b"#, "форматирование диска"),
        (#"\bdd\s+[^\n]*\bof=/dev/"#, "запись образа на устройство"),
        (#"\bcsrutil\s+disable\b"#, "отключение SIP"),
        (#"\bspctl\s+--master-disable\b"#, "отключение защиты системы")
    ]

    func beforeCall(_ call: ToolCall, context: ToolCallContext) async throws -> GuardVerdict {
        guard call.name == "bash" else { return .pass }
        let args = ToolRegistry.decodeArguments(call.arguments) ?? [:]
        guard let command = args["command"] as? String, !command.isEmpty else { return .pass }
        let lower = command.lowercased()
        for rule in Self.bashRules
        where lower.range(of: rule.pattern, options: .regularExpression) != nil {
            return .deny(
                reason: "необратимое действие: \(rule.reason)",
                guidance: "Это единственный класс запретов, который остаётся. "
                    + "Попроси человека выполнить команду вручную."
            )
        }
        return .pass
    }
}
