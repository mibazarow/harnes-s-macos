import XCTest
@testable import Harness

/// R52: one file policy for write/edit/patch/copy/move/restore. Every check here runs
/// on temporary directories; the live data folder is never touched.
final class FileSafetyPolicyTests: XCTestCase {
    private var root: URL!
    private var workspace: URL!
    private var versions: URL!
    private var trash: URL!
    private var database: AppDatabase!
    private var safety: FileSafetyService!

    override func setUpWithError() throws {
        root = URL(fileURLWithPath: NSTemporaryDirectory())
            .appendingPathComponent("filesafety-\(UUID().uuidString)", isDirectory: true)
        workspace = root.appendingPathComponent("work", isDirectory: true)
        versions = root.appendingPathComponent("versions", isDirectory: true)
        trash = root.appendingPathComponent("trash", isDirectory: true)
        try FileManager.default.createDirectory(at: workspace, withIntermediateDirectories: true)
        database = try AppDatabase(inMemory: true)
        safety = FileSafetyService(database: database, versionsDirectory: versions,
                                   trashDirectory: trash)
    }

    override func tearDownWithError() throws {
        try? FileManager.default.removeItem(at: root)
    }

    private func registry(safety: FileSafetyService? = nil) -> ToolRegistry {
        ToolRegistry(
            workspace: workspace, memory: nil, embeddings: nil, secrets: nil,
            skills: nil, mcp: nil, fileSafety: safety ?? self.safety
        )
    }

    private func call(_ name: String, _ object: [String: Any]) -> ToolCall {
        let data = try! JSONSerialization.data(withJSONObject: object)
        return ToolCall(id: UUID().uuidString, name: name,
                        arguments: String(decoding: data, as: UTF8.self))
    }

    private func write(_ text: String, _ relative: String) throws {
        let url = workspace.appendingPathComponent(relative)
        try FileManager.default.createDirectory(at: url.deletingLastPathComponent(),
                                                withIntermediateDirectories: true)
        try text.write(to: url, atomically: true, encoding: .utf8)
    }

    private func read(_ relative: String) throws -> String {
        try String(contentsOf: workspace.appendingPathComponent(relative), encoding: .utf8)
    }

    func testCopyIntoItselfAndSamePathAreRefused() async throws {
        try write("hello", "dir/a.txt")
        let tools = registry()

        let same = await tools.execute(call("fs_copy", ["from": "dir/a.txt", "to": "dir/a.txt"]))
        XCTAssertTrue(same.isError, same.output)
        XCTAssertTrue(same.output.contains("один и тот же файл"), same.output)

        let nested = await tools.execute(call("fs_copy", ["from": "dir", "to": "dir/sub"]))
        XCTAssertTrue(nested.isError, nested.output)
        XCTAssertTrue(nested.output.contains("внутри"), nested.output)
        XCTAssertEqual(try read("dir/a.txt"), "hello")
    }

    func testOverwriteSnapshotFailureLeavesTheDestinationUntouched() async throws {
        try write("new", "source.txt")
        try write("old", "destination.txt")
        // A file where the versions directory should be makes every snapshot fail.
        let brokenVersions = root.appendingPathComponent("broken-versions")
        try "not a directory".write(to: brokenVersions, atomically: true, encoding: .utf8)
        let broken = FileSafetyService(database: database, versionsDirectory: brokenVersions,
                                       trashDirectory: trash)

        let result = await registry(safety: broken).execute(call(
            "fs_copy", ["from": "source.txt", "to": "destination.txt", "overwrite": true]
        ))
        XCTAssertTrue(result.isError, result.output)
        XCTAssertTrue(result.output.contains("не сохранена"), result.output)
        XCTAssertEqual(try read("destination.txt"), "old", "прежний файл обязан остаться")

        // Once the restore point works again, the same call can be retried.
        let retry = await registry().execute(call(
            "fs_copy", ["from": "source.txt", "to": "destination.txt", "overwrite": true]
        ))
        XCTAssertFalse(retry.isError, retry.output)
        XCTAssertEqual(try read("destination.txt"), "new")
    }

    func testSymlinkToProtectedRootIsRefused() async throws {
        try FileManager.default.createSymbolicLink(
            at: workspace.appendingPathComponent("logs-link"),
            withDestinationURL: AppPaths.logsDirectory
        )
        let tools = registry()

        let write = await tools.execute(call(
            "fs_write", ["path": "logs-link/canary.txt", "content": "x"]
        ))
        XCTAssertTrue(write.isError, write.output)
        XCTAssertTrue(write.output.contains("служебные"), write.output)
    }

    func testMoveFromProtectedSourceIsRefused() async throws {
        let protected = AppPaths.logsDirectory.appendingPathComponent(
            "move-canary-\(UUID().uuidString).log"
        )
        try AppPaths.ensureDirectory(AppPaths.logsDirectory)
        try "x".write(to: protected, atomically: true, encoding: .utf8)
        defer { try? FileManager.default.removeItem(at: protected) }

        let result = await registry().execute(call(
            "fs_move", ["from": protected.path, "to": "stolen.log"]
        ))
        XCTAssertTrue(result.isError, result.output)
        XCTAssertTrue(FileManager.default.fileExists(atPath: protected.path))
    }

    func testBatchDeleteReportsBothPerformedAndFailed() async throws {
        try write("one", "good.txt")
        let tools = registry()

        let result = await tools.execute(call(
            "trash_paths", ["paths": ["good.txt", ".", "missing.txt"]]
        ))
        XCTAssertTrue(result.isError, result.output)
        XCTAssertTrue(result.output.contains("Уже в корзине"), result.output)
        XCTAssertTrue(result.output.contains("good.txt"), result.output)
        XCTAssertTrue(result.output.contains("рабочую папку"), result.output)
        XCTAssertTrue(result.output.contains("не найден") || result.output.contains("missing.txt"),
                      result.output)
        XCTAssertFalse(FileManager.default.fileExists(
            atPath: workspace.appendingPathComponent("good.txt").path
        ))
    }

    func testRestoreIntoForbiddenPathIsRefusedBeforeTheMove() async throws {
        let protected = AppPaths.logsDirectory.appendingPathComponent(
            "restore-canary-\(UUID().uuidString).txt"
        )
        try AppPaths.ensureDirectory(AppPaths.logsDirectory)
        try "saved".write(to: protected, atomically: true, encoding: .utf8)
        defer { try? FileManager.default.removeItem(at: protected) }
        let entry = try await safety.trash(protected)

        let result = await registry().execute(call("restore_trashed", ["id": entry.id]))
        XCTAssertTrue(result.isError, result.output)
        XCTAssertTrue(result.output.contains("служебные"), result.output)
        XCTAssertFalse(FileManager.default.fileExists(atPath: protected.path))
        XCTAssertTrue(FileManager.default.fileExists(atPath: entry.storedPath))
    }

    func testRestoreSurvivesDatabaseFailureAndReconciles() async throws {
        try write("keep", "file.txt")
        let original = workspace.appendingPathComponent("file.txt")
        let entry = try await safety.trash(original)
        try await database.queue.write { db in
            try db.execute(sql: """
                CREATE TRIGGER fail_restore BEFORE UPDATE ON trash
                BEGIN SELECT RAISE(ABORT, 'boom'); END;
                """)
        }
        do {
            _ = try await safety.restore(entry.id)
            XCTFail("ошибка БД должна быть видна")
        } catch {
            XCTAssertTrue(error.localizedDescription.contains("Файл восстановлен"),
                          error.localizedDescription)
        }
        XCTAssertEqual(try String(contentsOf: original, encoding: .utf8), "keep")

        try await database.queue.write { db in
            try db.execute(sql: "DROP TRIGGER IF EXISTS fail_restore;")
        }
        try await safety.markRestored(entry.id)
        let left = try await safety.listTrash()
        XCTAssertTrue(left.isEmpty)
    }

    func testRestoreVersionRejectsAVersionOfAnotherFile() async throws {
        try write("a", "a.txt")
        try write("b", "b.txt")
        let saved = try await safety.snapshot(workspace.appendingPathComponent("a.txt"))
        let stored = try XCTUnwrap(saved)

        let result = await registry().execute(call("restore_version",
                                                    ["path": "b.txt", "version": stored]))
        XCTAssertTrue(result.isError, result.output)
        XCTAssertTrue(result.output.contains("не принадлежит"), result.output)
        XCTAssertEqual(try read("b.txt"), "b")

        let own = await registry().execute(call("restore_version",
                                                ["path": "a.txt", "version": stored]))
        XCTAssertFalse(own.isError, own.output)
        XCTAssertEqual(try read("a.txt"), "a")
    }
}
