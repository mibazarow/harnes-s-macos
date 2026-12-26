import XCTest
@testable import Harness

/// F8: typed, assigned and clipboard text is never journaled as characters.
final class JournalNoTextTests: XCTestCase {
    private let secret = "пароль-канарейка-987"

    func testActionJournalSummaryKeepsLengthOnly() {
        let keyboard = ActionJournal.summary(
            tool: "keyboard",
            args: #"{"action":"type","text":"пароль-канарейка-987"}"#
        )
        XCTAssertFalse(keyboard.contains(secret), keyboard)
        XCTAssertTrue(keyboard.contains("textLength"), keyboard)
        XCTAssertTrue(keyboard.contains("\(secret.count)"), keyboard)

        let ui = ActionJournal.summary(
            tool: "ui",
            args: #"{"action":"set_value","path":[0],"value":"пароль-канарейка-987"}"#
        )
        XCTAssertFalse(ui.contains(secret), ui)
        XCTAssertTrue(ui.contains("textLength"), ui)

        let clipboard = ActionJournal.summary(
            tool: "clipboard",
            args: #"{"action":"write","text":"пароль-канарейка-987"}"#
        )
        XCTAssertFalse(clipboard.contains(secret), clipboard)
        XCTAssertTrue(clipboard.contains("textLength"), clipboard)
    }

    func testRecordedRowsContainNoTypedText() async throws {
        let database = try AppDatabase(inMemory: true)
        let journal = ActionJournal(database: database)
        let drafts: [(String, String)] = [
            ("keyboard", #"{"action":"type","text":"пароль-канарейка-987"}"#),
            ("ui", #"{"action":"set_value","path":[0],"value":"пароль-канарейка-987"}"#),
            ("clipboard", #"{"action":"write","text":"пароль-канарейка-987"}"#)
        ]
        for (tool, args) in drafts {
            try await journal.record(ActionJournal.Draft(
                sessionID: "s", messageID: "m", step: 1, tool: tool, args: args,
                outcome: "done", model: "local", promptTokens: 0, completionTokens: 0,
                costUSD: 0, becauseKind: "message", becauseQuote: "проверь"
            ))
        }
        let entries = try await journal.list()
        XCTAssertEqual(entries.count, 3)
        for entry in entries {
            XCTAssertFalse(entry.argsSummary.contains(secret), entry.argsSummary)
            XCTAssertTrue(entry.argsSummary.contains("textLength"), entry.argsSummary)
        }
    }

    func testUIActionJournalHasNoTypedText() async throws {
        let directory = URL(fileURLWithPath: NSTemporaryDirectory())
            .appendingPathComponent("journal-notext-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let journal = UIActionJournalInterceptor(directory: directory)
        let context = ToolCallContext(workspace: directory, readOnly: false)

        _ = await journal.afterResult(
            ToolCall(id: "1", name: "keyboard",
                     arguments: #"{"action":"type","text":"пароль-канарейка-987"}"#),
            result: .ok("Набрано 22 символов."), context: context
        )
        _ = await journal.afterResult(
            ToolCall(id: "2", name: "ui",
                     arguments: #"{"action":"set_value","path":[0],"value":"пароль-канарейка-987"}"#),
            result: .ok("Значение установлено."), context: context
        )
        _ = await journal.afterResult(
            ToolCall(id: "3", name: "clipboard",
                     arguments: #"{"action":"write","text":"пароль-канарейка-987"}"#),
            result: .ok("Записано 22 символов в буфер."), context: context
        )
        _ = await journal.afterResult(
            ToolCall(id: "4", name: "clipboard", arguments: #"{"action":"read"}"#),
            result: .ok("буфер: пароль-канарейка-987"), context: context
        )

        let log = try String(
            contentsOf: directory.appendingPathComponent("ui_actions.log"), encoding: .utf8
        )
        XCTAssertFalse(log.contains(secret), log)
        XCTAssertTrue(log.contains("textLength"), log)
    }
}
