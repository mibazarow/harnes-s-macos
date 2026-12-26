import XCTest
@testable import Harness

/// R64: a fold may shorten old prose, but it must never lose the newest state, and a
/// tool-only step remains distinguishable from a successful one.
@MainActor
final class CompactionSemanticTests: XCTestCase {
    func testTenFoldsKeepTheLatestCorrectionAndPendingVerification() {
        var summary = "## Цель\n- Довести порт до рабочего состояния"
        for index in 0..<10 {
            let filler = String(repeating: "шаг \\(index) ", count: 1_200)
            let latest = index == 9
                ? "\n## Состояние\n- Исправление: порт 4000\n- Проверка ещё не завершена"
                : ""
            summary = CompactionService.merge(
                previous: summary, delta: filler + latest
            )
        }
        XCTAssertTrue(summary.contains("порт 4000"), "последнее исправление видно")
        XCTAssertTrue(summary.contains("Проверка ещё не завершена"), "незавершённость видна")
        XCTAssertTrue(summary.contains("## Цель"), "начало истории не потеряно целиком")
        XCTAssertLessThanOrEqual(summary.count, CompactionService.summaryLimit + 200)
    }

    func testNewDeltaIsNeverDroppedWhenOldSummaryIsFull() {
        let old = String(repeating: "старое ", count: 5_000)
        let merged = CompactionService.merge(previous: old, delta: "НОВОЕ СОСТОЯНИЕ")
        XCTAssertTrue(merged.contains("НОВОЕ СОСТОЯНИЕ"))
        XCTAssertTrue(merged.hasSuffix("НОВОЕ СОСТОЯНИЕ"))
    }

    func testToolOnlyStepsStayDistinguishable() {
        var assistant = ChatMessage(role: .assistant, text: "")
        assistant.exchanges = [
            ToolExchange(callID: "1", name: "fs_write", arguments: "{}",
                         output: "written", isError: false),
            ToolExchange(callID: "2", name: "bash", arguments: "{}",
                         output: "command failed", isError: true)
        ]
        let trace = ChatStore.toolTrace(assistant.exchanges)
        XCTAssertTrue(trace.contains("fs_write [ok]"), trace)
        XCTAssertTrue(trace.contains("bash [error]"), trace)

        let message = ContextMessage(id: 0, role: "assistant", text: "", extra: trace)
        let summarizable = CompactionService.summarizable([message])
        XCTAssertEqual(summarizable.count, 1, "tool-only шаг не выбрасывается")
        XCTAssertTrue(summarizable[0].extra.contains("bash [error]"))
    }
}
