import XCTest
@testable import Harness

/// R62 (early): a destructive search is exact. A miss must not fall back to recent
/// records, and the preview and the deletion must name the same row IDs.
final class MemoryForgetTests: XCTestCase {
    private var memory: MemoryService!

    override func setUp() async throws {
        memory = MemoryService(database: try AppDatabase(inMemory: true))
        _ = try await memory.add("Пароль от почты хранится в сейфе под алиасом mail")
        _ = try await memory.add("Проект Харнес собирается через xcodebuild")
        _ = try await memory.add("Любимый редактор — Sublime Text")
    }

    func testMissDeletesNothingAndDoesNotNominateRecentRecords() async throws {
        let before = try await memory.list()
        let removed = try await memory.forget(query: "зюйдвест-октава")

        XCTAssertTrue(removed.isEmpty)
        let after = try await memory.list()
        XCTAssertEqual(after.map(\.id), before.map(\.id))
    }

    func testPreviewAndForgetNameTheSameRows() async throws {
        let preview = try await memory.forgetPreview(query: "пароль почты")
        XCTAssertEqual(preview.count, 1)

        let removed = try await memory.forget(query: "пароль почты")
        XCTAssertEqual(removed.map(\.id), preview.map(\.id))
        let remaining = try await memory.list()
        XCTAssertTrue(remaining.allSatisfy { $0.id != preview[0].id })
    }

    func testPinnedRecordNeedsAnExplicitForce() async throws {
        let pinned = try await memory.add("Правило: не пушить в master", pinned: true)

        let gentle = try await memory.forgetPreview(query: "не пушить")
        XCTAssertFalse(gentle.contains { $0.id == pinned.id })

        let forced = try await memory.forgetPreview(query: "не пушить", force: true)
        XCTAssertTrue(forced.contains { $0.id == pinned.id })
        let stillThere = try await memory.item(id: pinned.id)
        XCTAssertNotNil(stillThere)
    }
}
