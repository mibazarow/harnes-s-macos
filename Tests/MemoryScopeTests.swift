import XCTest
@testable import Harness

/// R57: personal memory plus the current project is the default view. Another project
/// is reachable only by naming it, history only with an explicit flag.
final class MemoryScopeTests: XCTestCase {
    private var database: AppDatabase!
    private var memory: MemoryService!
    private let alpha = "/tmp/harness-projects/alpha"
    private let beta = "/tmp/harness-projects/beta"

    override func setUp() async throws {
        database = try AppDatabase(inMemory: true)
        memory = MemoryService(database: database)
    }

    @discardableResult
    private func add(_ text: String, root: String, pinned: Bool = false,
                     area: String = "fact", importance: Int = 1,
                     supersedesID: Int64? = nil) async throws -> MemoryItem {
        try await memory.add(
            text, scope: "project", pinned: pinned, contentHash: UUID().uuidString,
            area: area, workspaceRoot: root, supersedesID: supersedesID,
            importance: importance
        )
    }

    private func alphaView(history: Bool = false) -> MemoryVisibility {
        var visibility = MemoryVisibility.current(projectRoot: alpha)
        visibility.includeHistory = history
        return visibility
    }

    func testIdenticalTextInTwoProjectsStaysTwoRecords() async throws {
        let text = "Деплой идёт через rsync на боевой сервер"
        let first = try await add(text, root: alpha)
        let second = try await add(text, root: beta)

        XCTAssertNotEqual(first.id, second.id, "текст не должен сливать два проекта")
        let alphaHits = try await memory.search("деплой rsync", visibility: alphaView())
        XCTAssertEqual(alphaHits.map(\.id), [first.id])
        let betaHits = try await memory.search(
            "деплой rsync", visibility: .current(projectRoot: beta)
        )
        XCTAssertEqual(betaHits.map(\.id), [second.id])
    }

    func testSameProjectStillDeduplicates() async throws {
        let text = "Релиз собирается через xcodebuild"
        let first = try await memory.add(text, scope: "project", workspaceRoot: alpha)
        let restated = try await memory.add(text, scope: "project", workspaceRoot: alpha)
        XCTAssertEqual(restated.id, first.id)
    }

    func testWorkspaceSwitchChangesSearchListAndOverview() async throws {
        let personal = try await memory.add("Личное правило: отвечать коротко")
        let alphaItem = try await add("В проекте Альтера ключ лежит в сейфе", root: alpha)
        let betaItem = try await add("В проекте Бета ключ лежит в столе", root: beta)
        let pinned = try await add("Решение Альтеры: релиз по пятницам", root: alpha,
                                   pinned: true, area: "decision")

        let hits = try await memory.search("ключ", visibility: alphaView())
        XCTAssertTrue(hits.contains { $0.id == alphaItem.id })
        XCTAssertFalse(hits.contains { $0.id == betaItem.id })

        let list = try await memory.list(visibility: alphaView())
        XCTAssertTrue(list.contains { $0.id == personal.id })
        XCTAssertTrue(list.contains { $0.id == alphaItem.id })
        XCTAssertFalse(list.contains { $0.id == betaItem.id })

        let overview = try await memory.overview(visibility: alphaView())
        XCTAssertTrue(overview.contains { $0.id == pinned.id })
        XCTAssertFalse(overview.contains { $0.id == betaItem.id })

        let section = try await memory.querySection(for: "ключ", excluding: [],
                                                     visibility: alphaView())
        XCTAssertTrue(section.items.contains { $0.id == alphaItem.id })
        XCTAssertFalse(section.items.contains { $0.id == betaItem.id })
    }

    func testNormalSearchHidesHistoryAndHistoryModeFindsIt() async throws {
        let old = try await add("Порт приложения был 3000", root: alpha)
        let new = try await add("Порт приложения теперь 4000", root: alpha,
                                supersedesID: old.id)

        let normal = try await memory.search("порт приложения 3000", visibility: alphaView())
        XCTAssertFalse(normal.contains { $0.id == old.id }, "прежняя версия не должна быть текущей")
        XCTAssertTrue(normal.contains { $0.id == new.id })

        let history = try await memory.search(
            "порт приложения 3000", visibility: alphaView(history: true)
        )
        XCTAssertTrue(history.contains { $0.id == old.id })
        let successor = try await memory.successor(of: old.id)
        XCTAssertEqual(successor, new.id,
                       "историческая запись должна указывать на замену")
    }

    func testCrossProjectLinkDoesNotWidenTheView() async throws {
        let alphaItem = try await add("Альтера использует PostgreSQL 15", root: alpha)
        let betaItem = try await add("Барбара использует SQLite", root: beta)
        try await memory.link(alphaItem.id, betaItem.id)

        let hits = try await memory.search("Альтера PostgreSQL", visibility: alphaView())
        XCTAssertTrue(hits.contains { $0.id == alphaItem.id })
        XCTAssertFalse(hits.contains { $0.id == betaItem.id },
                       "сосед из другого проекта не должен расширять выборку")
    }

    func testArchivedRecordIsNotVisibleThroughSearchOrItems() async throws {
        let archived = try await add("Одноразовый контекст проекта", root: alpha,
                                     importance: 0)
        _ = try await memory.pruneUnused(olderThanDays: -1)

        let hits = try await memory.search("одноразовый контекст", visibility: alphaView())
        XCTAssertFalse(hits.contains { $0.id == archived.id })
        let byID = await memory.items(ids: [archived.id], visibility: alphaView())
        XCTAssertNil(byID[archived.id])
        let history = try await memory.search(
            "одноразовый контекст", visibility: alphaView(history: true)
        )
        XCTAssertTrue(history.contains { $0.id == archived.id })
    }

    func testSemanticMatchesFilterBeforeTopK() async throws {
        let embeddings = EmbeddingsService(database: database)
        let alphaItem = try await add("Вектор альфы", root: alpha)
        let betaItem = try await add("Вектор беты", root: beta)
        try await embeddings.store(refKind: "memory", refID: String(alphaItem.id),
                                   vector: .init(values: [Float(1), Float(0)], model: "test"), textHash: "a")
        try await embeddings.store(refKind: "memory", refID: String(betaItem.id),
                                   vector: .init(values: [Float(1), Float(0)], model: "test"), textHash: "b")

        let alphaMatches = try await embeddings.bestMatches(
            refKind: "memory", query: [Float(1), Float(0)], limit: 10, visibility: alphaView()
        )
        XCTAssertEqual(alphaMatches.map(\.refID), [String(alphaItem.id)])
        let betaMatches = try await embeddings.bestMatches(
            refKind: "memory", query: [Float(1), Float(0)], limit: 10,
            visibility: .current(projectRoot: beta)
        )
        XCTAssertEqual(betaMatches.map(\.refID), [String(betaItem.id)])
    }
}
