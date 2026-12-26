import XCTest
import GRDB
@testable import Harness

/// R55: backup is a verified snapshot with a manifest; restore is staged and applied by
/// the next launch, never by copying a live WAL file over an open database.
@MainActor
final class BackupRestoreTests: XCTestCase {
    private var root: URL!
    private var dbPath: URL!
    private var config: URL!
    private var backups: URL!
    private var legacy: URL!
    private var database: AppDatabase!
    private var service: BackupService!

    override func setUp() async throws {
        root = URL(fileURLWithPath: NSTemporaryDirectory())
            .appendingPathComponent("backup-\(UUID().uuidString)", isDirectory: true)
        dbPath = root.appendingPathComponent("database/harness.db")
        config = root.appendingPathComponent("config", isDirectory: true)
        backups = root.appendingPathComponent("backups", isDirectory: true)
        legacy = root.appendingPathComponent("oldbackup", isDirectory: true)
        try FileManager.default.createDirectory(at: config, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: legacy, withIntermediateDirectories: true)
        database = try AppDatabase(path: dbPath)
        service = BackupService(
            database: database, backupsDirectory: backups, databasePath: dbPath,
            configDirectory: config, legacyDirectory: legacy
        )
    }

    override func tearDown() async throws {
        try? FileManager.default.removeItem(at: root)
    }

    private func writeConfig(_ text: String) throws {
        try text.write(to: config.appendingPathComponent("settings.json"),
                       atomically: true, encoding: .utf8)
    }

    private func seed(memory text: String) async throws {
        let memory = MemoryService(database: database)
        _ = try await memory.add(text, contentHash: UUID().uuidString)
    }

    func testCreateWritesAManifestOnlyAfterIntegrityVerification() async throws {
        try writeConfig(#"{"theme":"old"}"#)
        try await seed(memory: "Сервер альфа на Ubuntu")
        _ = try await servicesHistory().upsert(.init(
            clientID: "m", role: .user, text: "вопрос", reasoning: nil,
            status: "complete", sequence: 1
        ))

        let manifest = try await service.create(note: "ночной")
        XCTAssertTrue(manifest.verified)
        XCTAssertEqual(manifest.counts["messages"], 1)
        XCTAssertEqual(manifest.counts["memory"], 1)
        XCTAssertTrue(manifest.files.contains("config"))
        XCTAssertTrue(FileManager.default.fileExists(
            atPath: backups.appendingPathComponent(manifest.id)
                .appendingPathComponent("manifest.json").path
        ))

        let records = try await service.list()
        XCTAssertEqual(records.count, 1)
        XCTAssertTrue(records[0].verified)
        XCTAssertFalse(records[0].legacy)
    }

    private func servicesHistory() -> ChatHistoryService {
        ChatHistoryService(database: database)
    }

    func testDryRunDoesNotStageAnything() async throws {
        try writeConfig("old")
        try await seed(memory: "старое состояние сервера")
        let manifest = try await service.create()
        let summary = try await service.restore(manifest.id, dryRun: true,
                                                writersStopped: true)
        XCTAssertTrue(summary.contains("Dry-run"), summary)
        let marker = dbPath.deletingLastPathComponent()
            .appendingPathComponent("restore-pending.json")
        XCTAssertFalse(FileManager.default.fileExists(atPath: marker.path))
        let hits = try await MemoryService(database: database).search("старое")
        XCTAssertFalse(hits.isEmpty)
    }

    func testRestoreNeedsStoppedWriters() async throws {
        try await seed(memory: "Полезная запись памяти")
        let manifest = try await service.create()
        do {
            _ = try await service.restore(manifest.id, writersStopped: false)
            XCTFail("без остановленных писателей restore должен отказать")
        } catch {
            XCTAssertTrue(error.localizedDescription.contains("писател"),
                          error.localizedDescription)
        }
    }

    func testStagedRestoreReplacesDataOnNextLaunchAndKeepsAPreRestoreCopy() async throws {
        try writeConfig("old-settings")
        try await seed(memory: "старое состояние")
        let manifest = try await service.create()

        try writeConfig("new-settings")
        try await seed(memory: "новое состояние после бэкапа")

        _ = try await service.restore(manifest.id, writersStopped: true)
        let marker = dbPath.deletingLastPathComponent()
            .appendingPathComponent("restore-pending.json")
        XCTAssertTrue(FileManager.default.fileExists(atPath: marker.path))
        let preRestore = try await service.list()
            .contains { $0.id.hasPrefix("pre-restore-") }
        XCTAssertTrue(preRestore, "текущая база должна быть сохранена перед заменой")

        // Next launch: a new database instance applies the staged file.
        let restarted = try AppDatabase(path: dbPath)
        let memory = MemoryService(database: restarted)
        let hits = try await memory.search("состояние", visibility: .all)
        XCTAssertTrue(hits.contains { $0.content.contains("старое") })
        XCTAssertFalse(hits.contains { $0.content.contains("новое") })
        XCTAssertFalse(FileManager.default.fileExists(atPath: marker.path))

        let restoredConfig = try String(
            contentsOf: config.appendingPathComponent("settings.json"), encoding: .utf8
        )
        XCTAssertEqual(restoredConfig, "old-settings")
    }

    func testCorruptCopyFailsVerificationAndLosesTheVerifiedMark() async throws {
        try await seed(memory: "Полезная запись памяти")
        let manifest = try await service.create()
        let copy = backups.appendingPathComponent(manifest.id)
            .appendingPathComponent("harness.db")
        try Data("not a database".utf8).write(to: copy)

        do {
            _ = try await service.verify(manifest.id)
            XCTFail("повреждённая копия не должна проходить verify")
        } catch {}
        let record = try await service.list().first { $0.id == manifest.id }
        XCTAssertEqual(record?.verified, false)
    }

    func testMissingArtifactAndNewerSchemaAreRefused() async throws {
        try await seed(memory: "Полезная запись памяти")
        let manifest = try await service.create()
        let directory = backups.appendingPathComponent(manifest.id)
        try FileManager.default.removeItem(at: directory.appendingPathComponent("config"))
        do {
            _ = try await service.verify(manifest.id)
            XCTFail("манифест ссылается на отсутствующий config")
        } catch {}

        let second = try await service.create()
        let copy = backups.appendingPathComponent(second.id)
            .appendingPathComponent("harness.db")
        let queue = try DatabaseQueue(path: copy.path)
        let columns = try await queue.read { try $0.columns(in: "grdb_migrations").map(\.name) }
        try await queue.write { db in
            if columns.contains("appliedAt") {
                try db.execute(sql: """
                    INSERT INTO grdb_migrations (identifier, appliedAt)
                    VALUES ('v999_future', ?)
                    """, arguments: [Date().ISO8601Format()])
            } else {
                try db.execute(sql: "INSERT INTO grdb_migrations (identifier) VALUES ('v999_future')")
            }
        }
        do {
            _ = try await service.verify(second.id)
            XCTFail("копия новее схемы должна быть отклонена")
        } catch {
            XCTAssertTrue(error.localizedDescription.contains("новее"),
                          error.localizedDescription)
        }
    }

    func testLegacyBackupFolderStaysReadableButUnverified() async throws {
        try Data().write(to: legacy.appendingPathComponent("memory-1.db"))
        let records = try await service.list()
        let old = try XCTUnwrap(records.first { $0.legacy })
        XCTAssertFalse(old.verified)
        XCTAssertEqual(old.note, "старая копия без манифеста")
    }
}
