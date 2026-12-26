import Foundation

/// R19.7: one JSON line per GUI action in `logs/ui_actions.log`. The agent must be able
/// to prove what it pressed; the person must be able to read it without decoding.
enum UIActionJournal {
    /// The journal is also written outside a tool call — the stop hotkey has no call —
    /// so the writer is shared instead of living inside the interceptor.
    static func append(_ entry: [String: String], directory: URL = AppPaths.logsDirectory) {
        guard let data = try? JSONSerialization.data(withJSONObject: entry, options: [.sortedKeys]),
              let line = String(data: data, encoding: .utf8) else { return }
        append(line: line, directory: directory)
    }

    /// Synchronous on purpose: a lock must not be held across an await.
    static func append(line: String, directory: URL = AppPaths.logsDirectory) {
        let fileURL = directory.appendingPathComponent("ui_actions.log")
        lock.lock()
        defer { lock.unlock() }
        try? AppPaths.ensureDirectory(fileURL.deletingLastPathComponent())
        if !FileManager.default.fileExists(atPath: fileURL.path) {
            FileManager.default.createFile(
                atPath: fileURL.path, contents: nil, attributes: [.posixPermissions: 0o600]
            )
        }
        if let handle = try? FileHandle(forWritingTo: fileURL) {
            defer { try? handle.close() }
            _ = try? handle.seekToEnd()
            try? handle.write(contentsOf: Data((line + "\n").utf8))
        }
    }

    private static let lock = NSLock()
}

final class UIActionJournalInterceptor: ToolInterceptor, @unchecked Sendable {
    let name = "ui_journal"
    private let directory: URL

    init(directory: URL = AppPaths.logsDirectory) {
        self.directory = directory
    }

    func afterResult(
        _ call: ToolCall, result: ToolResult, context: ToolCallContext
    ) async -> ToolResult {
        guard ["ui", "mouse", "keyboard", "clipboard"].contains(call.name) else { return result }
        let args = ToolRegistry.decodeArguments(call.arguments) ?? [:]
        let action = (args["action"] as? String)?.lowercased() ?? ""
        // F8: the same length-only rule as the action journal; clipboard content that is
        // read back is described by length too, never copied into the log.
        let summary = ActionJournal.summary(tool: call.name, args: call.arguments)
        var head = String(result.output.prefix(200))
        if call.name == "clipboard" {
            head = "буфер: \(result.output.count) символов (текст не журналируется)"
        } else if call.name == "keyboard" || call.name == "ui",
                  ["type", "set_value", "press"].contains(action) {
            head = result.isError ? String(result.output.prefix(200)) : "ok"
        }
        let entry: [String: String] = [
            "at": ISO8601DateFormatter().string(from: Date()),
            "tool": call.name,
            "args": summary,
            "result": result.isError ? "error" : "ok",
            "head": head
        ]
        UIActionJournal.append(entry, directory: directory)
        return result
    }
}
