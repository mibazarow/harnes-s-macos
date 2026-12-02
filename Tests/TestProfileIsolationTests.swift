import XCTest
@testable import Harness

/// R56: an in-memory database is not a test profile. Every path the app writes —
/// artifacts, logs, backups, config — must leave the user's real data folder alone.
final class TestProfileIsolationTests: XCTestCase {
    private var liveDataDirectory: URL {
        FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("HARNES_S_DATA", isDirectory: true)
    }

    func testDataDirectoryIsATemporaryTestProfile() throws {
        try XCTSkipIf(
            ProcessInfo.processInfo.environment["HARNESS_DATA_DIR"] != nil,
            "HARNESS_DATA_DIR намеренно переопределяет профиль"
        )
        let isolated = AppPaths.dataDirectory.standardizedFileURL
        XCTAssertNotEqual(isolated, liveDataDirectory.standardizedFileURL,
                          "тесты не должны писать в живую папку")
        let temporary = FileManager.default.temporaryDirectory.standardizedFileURL
        XCTAssertTrue(isolated.path.hasPrefix(temporary.path), isolated.path)
        XCTAssertTrue(isolated.lastPathComponent == String(getpid()), isolated.path)
    }

    func testArtifactsGoToTheIsolatedProfile() async throws {
        let journal = ActionJournal(database: try AppDatabase(inMemory: true))
        try await journal.record(.init(
            sessionID: "s", messageID: "m", step: 1, tool: "fs_read", args: "{}",
            outcome: "done", model: "local", promptTokens: 0, completionTokens: 0,
            costUSD: 0, becauseKind: "message", becauseQuote: "проверь"
        ))

        let url = try await journal.export(
            from: Date().addingTimeInterval(-60), to: Date().addingTimeInterval(60)
        )
        defer { try? FileManager.default.removeItem(at: url) }

        let temporary = FileManager.default.temporaryDirectory.standardizedFileURL
        XCTAssertTrue(url.standardizedFileURL.path.hasPrefix(temporary.path), url.path)
        XCTAssertTrue(url.standardizedFileURL.path.hasPrefix(
            AppPaths.artifactsDirectory.standardizedFileURL.path
        ), url.path)
    }
}
