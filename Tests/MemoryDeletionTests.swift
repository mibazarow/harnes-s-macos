import XCTest
import GRDB
@testable import Harness

/// R60: "forget" is a cascade plus a hash-only tombstone; "avoid" hides without
/// deleting; local-only records never reach an external prompt.
final class MemoryDeletionTests: XCTestCase {
    private var database: AppDatabase!
    private var memory: MemoryService!

    override func setUp() async throws {
        database = try AppDatabase(inMemory: true)
        memory = MemoryService(database: database)
    }

    func testForgetRemovesEveryDerivedRowAndLeavesHashOnlyTombstone() async throws {
        let item = try await memory.add(
            "Сервер Альтера хранит ключ в сейфе", quote: "ключ в сейфе",
            quoteVerified: true, sourceClientID: "m1", quoteHash: "qh"
        )
        let other = try await memory.add("Другая запись для связи")
        try await memory.link(item.id, other.id)
        try await memory.touch(ids: [item.id], kind: .used)
        let vectors = EmbeddingsService(database: database)
        try await vectors.store(
            refKind: "memory", refID: String(item.id),
            vector: .init(values: [1], model: "test"), textHash: "h"
        )

        _ = try await memory.forget(query: "#\(item.id)", force: true)
        let left = try await memory.item(id: item.id)
        XCTAssertNil(left)
        let counts = try await database.queue.read { db in
            (try Int.fetchOne(db, sql: "SELECT COUNT(*) FROM embeddings WHERE ref_id = ?",
                              arguments: [String(item.id)]) ?? -1,
             try Int.fetchOne(db, sql: "SELECT COUNT(*) FROM memory_links WHERE from_id = ? OR to_id = ?",
                              arguments: [item.id, item.id]) ?? -1,
             try Int.fetchOne(db, sql: "SELECT COUNT(*) FROM memory_events WHERE memory_id = ?",
                              arguments: [item.id]) ?? -1,
             try Int.fetchOne(db, sql: "SELECT COUNT(*) FROM memory_tombstones") ?? -1)
        }
        XCTAssertEqual(counts.0, 0)
        XCTAssertEqual(counts.1, 0)
        XCTAssertEqual(counts.2, 0)
        XCTAssertEqual(counts.3, 1)
        let tombstoneHash = try await database.queue.read { db in
            try String.fetchOne(db, sql: "SELECT content_hash FROM memory_tombstones")
        }
        XCTAssertEqual(tombstoneHash, MemoryService.hash(item.content))
    }

    func testTombstoneBlocksReExtractionAndSurvivesAReplayedRow() async throws {
        let item = try await memory.add(
            "Удаляемая привычка пить кофе ночью", quote: "кофе ночью",
            quoteVerified: true, sourceClientID: "src", quoteHash: "q-hash"
        )
        _ = try await memory.forget(query: "#\(item.id)", force: true)
        let tombstoned = try await memory.sourceExists(clientID: "src", quoteHash: "q-hash")
        XCTAssertTrue(tombstoned)

        // Simulate an old backup restoring the row.
        try await database.queue.write { db in
            try db.execute(sql: """
                INSERT INTO memory (scope, content, kind, area, tags, source, pinned,
                    content_hash, created_at, updated_at)
                VALUES ('user', ?, 'fact', 'fact', '[]', 'backup', 0, ?, ?, ?)
                """, arguments: [
                    item.content, MemoryService.hash(item.content),
                    Timestamps.now(), Timestamps.now()
                ])
        }
        let removed = try await memory.applyTombstones()
        XCTAssertEqual(removed, 1)
        let hits = try await memory.search("кофе ночью")
        XCTAssertFalse(hits.contains { $0.content.contains("кофе ночью") })
    }

    func testAvoidHidesWithoutDeletingAndPreviewChangesNothing() async throws {
        let item = try await memory.add("Неверная заметка о ноутбуке")
        try await memory.avoid(ids: [item.id])
        let stored = try await memory.item(id: item.id)
        XCTAssertEqual(stored?.archived, true)
        XCTAssertEqual(stored?.trust, "stale")
        XCTAssertNotNil(stored, "история не удалена")

        let preview = try await memory.forgetPreview(query: "#\(item.id)", force: true)
        XCTAssertEqual(preview.first?.archived, true,
                       "предпросмотр показывает, что запись уже в архиве")
        let still = try await memory.item(id: item.id)
        XCTAssertNotNil(still, "предпросмотр ничего не удаляет")
    }

    func testSupersededOldDoesNotBecomeCurrentWhenTheNewIsForgotten() async throws {
        let old = try await memory.add("Порт 3000")
        let new = try await memory.add("Порт 4000", contentHash: UUID().uuidString,
                                       supersedesID: old.id)
        _ = try await memory.forget(query: "#\(new.id)", force: true)
        let hits = try await memory.search("порт")
        XCTAssertFalse(hits.contains { $0.id == old.id },
                       "старая версия не возвращается как текущая")
        XCTAssertFalse(hits.contains { $0.id == new.id })
    }

    func testLocalOnlyRecordIsHiddenFromAnExternalPrompt() async throws {
        let item = try await memory.add(
            "Личный адрес сервера", pinned: true, area: "decision",
            quote: "личный адрес", quoteVerified: true, localOnly: true
        )
        var external = MemoryVisibility.current(projectRoot: nil)
        let hidden = try await memory.forPrompt(visibility: external)
        XCTAssertFalse(hidden.contains { $0.id == item.id })

        external.allowLocalOnly = true
        let local = try await memory.forPrompt(visibility: external)
        XCTAssertTrue(local.contains { $0.id == item.id })
    }

    func testBackupDeletionNeedsASeparateConfirmation() async throws {
        let root = URL(fileURLWithPath: NSTemporaryDirectory())
            .appendingPathComponent("bk-\(UUID().uuidString)", isDirectory: true)
        let config = root.appendingPathComponent("config", isDirectory: true)
        try FileManager.default.createDirectory(at: config, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let service = BackupService(
            database: database,
            backupsDirectory: root.appendingPathComponent("backups"),
            databasePath: root.appendingPathComponent("database/harness.db"),
            configDirectory: config,
            legacyDirectory: root.appendingPathComponent("legacy")
        )
        let manifest = try await service.create()
        do {
            try await service.delete(manifest.id, confirmed: false)
            XCTFail("без подтверждения бэкап не удаляется")
        } catch {}
        try await service.delete(manifest.id, confirmed: true)
        let records = try await service.list()
        XCTAssertFalse(records.contains { $0.id == manifest.id })
    }
}
