import XCTest
@testable import Harness

/// R60: observed/valid time is separate from creation time; supersede is validated;
/// entities are explicit; similarity never rewrites meaning.
final class MemoryTimeTests: XCTestCase {
    private var database: AppDatabase!
    private var memory: MemoryService!

    override func setUp() async throws {
        database = try AppDatabase(inMemory: true)
        memory = MemoryService(database: database)
    }

    private func days(_ count: Int) -> Date {
        Date().addingTimeInterval(Double(count) * 86_400)
    }

    func testAsOfReturnsWhatWasTrueThenNotNow() async throws {
        let old = try await memory.add(
            "Порт приложения 3000", contentHash: UUID().uuidString,
            claimType: "fact", observedAt: days(-20), validFrom: days(-20),
            validTo: days(-5)
        )
        let new = try await memory.add(
            "Порт приложения 4000", contentHash: UUID().uuidString,
            supersedesID: old.id, claimType: "fact", observedAt: days(-1),
            validFrom: days(-5)
        )
        let then = try await memory.searchAt("порт приложения", at: days(-10))
        XCTAssertTrue(then.contains { $0.id == old.id })
        XCTAssertFalse(then.contains { $0.id == new.id }, "нового тогда ещё не было")

        let now = try await memory.search("порт приложения")
        XCTAssertTrue(now.contains { $0.id == new.id })
        XCTAssertFalse(now.contains { $0.id == old.id })

        let reloaded = try await memory.item(id: old.id)
        XCTAssertEqual(reloaded?.validTo, ISO8601DateFormatter().string(from: days(-5)))
        XCTAssertEqual(reloaded?.claimType, "fact")
    }

    func testExactDuplicateAddsASourceWithoutChangingContent() async throws {
        let first = try await memory.add("Сервер на Ubuntu")
        let again = try await memory.add(
            "Сервер на Ubuntu", quote: "сервер на ubuntu", quoteVerified: true,
            sourceClientID: "m1", quoteHash: "qh"
        )
        XCTAssertEqual(first.id, again.id)
        let reloaded = try await memory.item(id: first.id)
        XCTAssertEqual(reloaded?.content, "Сервер на Ubuntu")
        XCTAssertEqual(reloaded?.sourceClientID, "m1")
        XCTAssertEqual(reloaded?.quote, "сервер на ubuntu")
    }

    func testSupersedeRejectsWrongScopeAndCycles() async throws {
        let user = try await memory.add("Пользовательский факт")
        let project = try await memory.add("Проектный факт", scope: "project",
                                           workspaceRoot: "/p")
        do {
            try await memory.supersede(old: user.id, with: project.id)
            XCTFail("разные scope нельзя связывать заменой")
        } catch {}

        let old = try await memory.add("Порт 3000")
        let new = try await memory.add("Порт 4000", contentHash: UUID().uuidString,
                                       supersedesID: old.id)
        do {
            try await memory.supersede(old: new.id, with: old.id)
            XCTFail("цикл замены запрещён")
        } catch {}
    }

    func testExplicitEntitiesAndAliasesDoNotMergeByDisplayName() async throws {
        let alpha = try await memory.resolveEntity("Альтера", scope: "user")
        let alphaAgain = try await memory.resolveEntity("Альтера", scope: "user")
        XCTAssertEqual(alpha, alphaAgain)
        let beta = try await memory.resolveEntity("Альтера", scope: "project",
                                                  workspaceRoot: "/p")
        XCTAssertNotEqual(alpha, beta, "одно имя в разных scope — разные сущности")

        try await memory.addEntityAlias(alpha, alias: "альтера")
        let byAlias = try await memory.entity(named: "альтера")
        XCTAssertEqual(byAlias, alpha)

        try await memory.addEntityAlias(beta, alias: "альтера")
        let ambiguous = try await memory.entity(named: "альтера")
        XCTAssertNil(ambiguous, "неоднозначный alias не угадывается")
    }

    func testCapitalisedWordNoLongerAutoLinksAPerson() async throws {
        let person = try await memory.add("Миха любит короткие ответы", area: "people")
        let fact = try await memory.add("Проект Харнес собирается через xcodebuild")
        let linked = try await database.queue.read { db in
            try Int.fetchOne(db, sql: """
                SELECT COUNT(*) FROM memory_links WHERE from_id = ? AND to_id = ?
                """, arguments: [fact.id, person.id]) ?? 0
        }
        XCTAssertEqual(linked, 0, "имя с заглавной буквы — не идентичность")
    }
}
