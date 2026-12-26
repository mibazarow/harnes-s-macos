import XCTest
@testable import Harness

/// R73: artifacts are addressable, scoped, and deletable without pretending a fresh file
/// at the same path is the same source.
final class ArtifactStoreTests: XCTestCase {
    private var database: AppDatabase!
    private var store: ArtifactStore!
    private var root: URL!

    override func setUp() async throws {
        root = URL(fileURLWithPath: NSTemporaryDirectory())
            .appendingPathComponent("artifacts-\(UUID().uuidString)", isDirectory: true)
        database = try AppDatabase(inMemory: true)
        store = ArtifactStore(database: database, root: root)
    }

    override func tearDown() async throws {
        try? FileManager.default.removeItem(at: root)
    }

    func testContentAfterTwentyThousandCharactersIsReadable() async throws {
        let body = String(repeating: "начало ", count: 4_000)
            + "\nПОЗДНИЙ ФАКТ: сервер в Казани\n"
        let data = Data(body.utf8)
        let meta = try await store.ingest(
            data: data, name: "log.txt", mime: "text/plain", scope: "user",
            source: "tool:bash"
        )
        XCTAssertGreaterThan(meta.bytes, 20_000)
        let tail = try await store.read(
            id: meta.id, offset: meta.bytes - 60, limit: 60,
            scope: "user", workspaceRoot: nil
        )
        XCTAssertTrue(tail.text.contains("Казани"), tail.text)
        let chunks = try await store.chunks(id: meta.id)
        XCTAssertGreaterThan(chunks.count, 1, "текст разбит на диапазоны")
    }

    func testSameContentIsOneArtifactAndForeignScopeIsRefused() async throws {
        let data = Data("одинаковый файл".utf8)
        let first = try await store.ingest(data: data, name: "a.txt", mime: "text/plain",
                                           scope: "user", source: "attach")
        let second = try await store.ingest(data: data, name: "b.txt", mime: "text/plain",
                                            scope: "user", source: "attach")
        XCTAssertEqual(first.id, second.id)

        do {
            _ = try await store.read(id: first.id, scope: "project",
                                     workspaceRoot: "/somewhere")
            XCTFail("чужой scope не должен читать artifact")
        } catch {}
    }

    func testDeletedArtifactIsUnavailableNotReplacedByPath() async throws {
        let meta = try await store.ingest(
            data: Data("секрет".utf8), name: "x.txt", mime: "text/plain",
            scope: "user", source: "attach"
        )
        try await store.delete(id: meta.id, scope: "user", workspaceRoot: nil)
        let missing = try? await store.meta(id: meta.id)
        XCTAssertNil(missing)
        do {
            _ = try await store.read(id: meta.id, scope: "user", workspaceRoot: nil)
            XCTFail("удалённый artifact недоступен")
        } catch {}
    }

    func testArtifactReadToolUsesTheSameScope() async throws {
        let meta = try await store.ingest(
            data: Data("строка один\nстрока два".utf8), name: "notes.txt",
            mime: "text/plain", scope: "user", source: "attach"
        )
        let registry = ToolRegistry(
            workspace: URL(fileURLWithPath: NSTemporaryDirectory()),
            memory: nil, embeddings: nil, secrets: nil, skills: nil, mcp: nil,
            artifacts: store
        )
        let result = await registry.execute(ToolCall(
            id: "1", name: "artifact_read",
            arguments: #"{"id":"\#(meta.id)","offset":0,"limit":100}"#
        ))
        XCTAssertFalse(result.isError, result.output)
        XCTAssertTrue(result.output.contains("строка два"), result.output)
    }
}
