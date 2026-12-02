import XCTest
@testable import Harness

/// R75: length is an explicit instruction; a direct request beats the stored profile.
@MainActor
final class AnswerLengthTests: XCTestCase {
    func testDirectRequestOverridesTheProfile() {
        let chat = ChatStore()
        chat.answerLength = "short"
        XCTAssertEqual(chat.effectiveAnswerLength(for: "дай подробное ТЗ"), "detailed")
        XCTAssertEqual(chat.effectiveAnswerLength(for: "коротко: что дальше?"), "short")
        XCTAssertEqual(chat.effectiveAnswerLength(for: "что дальше?"), "short")
    }

    func testInstructionsAreContentNotSampling() {
        let short = ChatStore.answerLengthInstruction("short")
        XCTAssertTrue(short.contains("2–5 предложений"), short)
        XCTAssertTrue(short.contains("полнота важнее"), short)
        let detailed = ChatStore.answerLengthInstruction("detailed")
        XCTAssertTrue(detailed.contains("не сокращай"), detailed)
        XCTAssertFalse(detailed.lowercased().contains("temperature"), detailed)
    }

    func testSettingsKeepTheChoice() {
        let defaults = UserDefaults(suiteName: "answer-length-\(UUID().uuidString)")!
        let settings = AppSettings(defaults: defaults)
        settings.answerLength = "detailed"
        let reloaded = AppSettings(defaults: defaults)
        XCTAssertEqual(reloaded.answerLength, "detailed")
    }
}
