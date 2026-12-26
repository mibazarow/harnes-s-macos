import XCTest
@testable import Harness

/// R71: the index is a verifiable derivative: deleted/empty files disappear, secrets
/// and .gitignore are not read, and a partial scan never deletes unseen files.
final class WorkspaceIndexCoverageTests: XCTestCase {
    private var root: URL!
    private var database: AppDatabase!
    private var memory: MemoryService!

    override func setUp() async throws {
        root = URL(fileURLWithPath: NSTemporaryDirectory())
            .appendingPathComponent("index-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        database = try AppDatabase(inMemory: true)
        memory = MemoryService(database: database)
    }

    override func tearDown() async throws {
        try? FileManager.default.removeItem(at: root)
    }

    private func write(_ name: String, _ text: String) throws {
        let url = root.appendingPathComponent(name)
        try FileManager.default.createDirectory(at: url.deletingLastPathComponent(),
                                                withIntermediateDirectories: true)
        try text.write(to: url, atomically: true, encoding: .utf8)
    }

    private func indexer(maxFiles: Int = 3_000) -> WorkspaceIndexer {
        WorkspaceIndexer(database: database, memory: memory, embeddings: nil,
                         maxFiles: maxFiles)
    }

    func testDeletedAndEmptiedFilesStopAnsweringAndCoverageIsStored() async throws {
        try write("Alpha.swift", "struct Alpha { let secretServer = \"alpha\" }")
        try write("Beta.md", "Заметка про бета сервер и его обновления")
        try write(".env", "API_KEY=canary")
        try write(".gitignore", "ignored/\n*.log\n")
        try write("ignored/Secret.swift", "struct Hidden { let password = \"canary\" }")

        let report = await indexer().index(root: root)
        XCTAssertTrue(report.complete)
        XCTAssertGreaterThanOrEqual(report.ignored, 1, "ignored/ не читался; скрытый .env отсекается ещё раньше")
        let alpha = try await memory.search("alpha", visibility: .all)
        XCTAssertFalse(alpha.isEmpty)

        try FileManager.default.removeItem(at: root.appendingPathComponent("Alpha.swift"))
        try "   ".write(to: root.appendingPathComponent("Beta.md"), atomically: true,
                        encoding: .utf8)
        let second = await indexer().index(root: root)
        XCTAssertTrue(second.complete)
        XCTAssertEqual(second.filesDeleted, 1)

        let gone = try await memory.search("alpha", visibility: .all)
        XCTAssertTrue(gone.isEmpty, "удалённый файл не отвечает")
        let emptied = try await memory.search("бета сервер", visibility: .all)
        XCTAssertTrue(emptied.isEmpty, "опустевший файл не отвечает")

        let coverage = try await indexer().coverage(root: root)
        XCTAssertEqual(coverage?.complete, true)
        XCTAssertEqual(coverage?.filesDeleted, 1)
        XCTAssertFalse(coverage?.generation.isEmpty ?? true)
    }

    func testLimitHitIsIncompleteAndDoesNotDeleteUnseenFiles() async throws {
        try write("A.swift", "struct A { let one = 1 }")
        try write("B.swift", "struct B { let two = 2 }")
        let first = await indexer().index(root: root)
        XCTAssertTrue(first.complete)
        XCTAssertEqual(first.filesSeen, 2)

        // A scan limited to one file must not treat the other file as deleted.
        let limited = await indexer(maxFiles: 1).index(root: root)
        XCTAssertFalse(limited.complete)
        XCTAssertTrue(limited.limitHit)
        XCTAssertEqual(limited.filesDeleted, 0)
        let coverage = try await indexer().coverage(root: root)
        XCTAssertEqual(coverage?.complete, false)
        XCTAssertTrue(coverage?.error?.contains("покрытие неполное") ?? false)
    }

    func testChunksCarryLineRangesAndOrdinal() {
        let text = (1...40).map { "строка \($0) про сервер" }.joined(separator: "\n")
        let pieces = WorkspaceIndexer.chunkRanges(text, size: 120, overlap: 20)
        XCTAssertFalse(pieces.isEmpty)
        XCTAssertEqual(pieces.first?.startLine, 1)
        XCTAssertEqual(pieces.map { $0.ordinal }, Array(0..<pieces.count))
        XCTAssertLessThanOrEqual(pieces.first!.endLine, 40)
    }
}
