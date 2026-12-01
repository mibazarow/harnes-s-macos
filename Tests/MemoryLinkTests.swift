import XCTest
@testable import Harness

/// R33.1: a query about a person surfaces facts linked to that person, even without a
/// word in common, and a link never outranks a direct match.
final class MemoryLinkTests: XCTestCase {
    func testPersonNameIsTheLongestCapitalisedWord() {
        XCTAssertEqual(MemoryService.personName("Миха — владелец этого мака"), "Миха")
        XCTAssertEqual(MemoryService.personName("Сергей Иванов"), "Сергей")
        XCTAssertNil(MemoryService.personName("просто заметка без имени"))
    }

    func testFactNamingAPersonIsLinkedAutomatically() async throws {
        let database = try AppDatabase(inMemory: true)
        let memory = MemoryService(database: database)

        let person = try await memory.add("Миха", area: "people", quote: "это Миха")
        let fact = try await memory.add("Миха любит тёмную тему в редакторе")

        let neighbours = await memory.neighbours(of: [person.id])
        XCTAssertEqual(neighbours[fact.id], person.id, "факт должен оказаться рядом с персоной")
    }

    func testQueryAboutPersonFindsLinkedFactWithoutSharedWords() async throws {
        let database = try AppDatabase(inMemory: true)
        let memory = MemoryService(database: database)

        let person = try await memory.add("Миха", area: "people", quote: "это Миха")
        let fact = try await memory.add("Пьёт чай без сахара")
        try await memory.link(person.id, fact.id, relation: "about")

        let hits = try await memory.search("Миха")
        XCTAssertEqual(hits.first?.id, person.id, "прямое совпадение идёт первым")

        let neighbours = await memory.neighbours(of: hits.map(\.id))
        XCTAssertEqual(neighbours[fact.id], person.id)
    }

    func testLinkWeightIsWeakerThanADirectMatch() {
        XCTAssertLessThan(HybridSearch.linkWeight, 1.0)
        XCTAssertGreaterThan(HybridSearch.linkWeight, 0)
    }

    func testLinksAreSymmetric() async throws {
        let database = try AppDatabase(inMemory: true)
        let memory = MemoryService(database: database)
        let a = try await memory.add("Проект Харнес", area: "fact")
        let b = try await memory.add("Собирается через xcodebuild", area: "fact")

        try await memory.link(a.id, b.id)
        let fromA = await memory.neighbours(of: [a.id])
        let fromB = await memory.neighbours(of: [b.id])
        XCTAssertEqual(fromA[b.id], a.id)
        XCTAssertEqual(fromB[a.id], b.id)
    }

    func testUnlinkRemovesBothDirections() async throws {
        let database = try AppDatabase(inMemory: true)
        let memory = MemoryService(database: database)
        let a = try await memory.add("Первая", area: "fact")
        let b = try await memory.add("Вторая", area: "fact")

        try await memory.link(a.id, b.id)
        try await memory.unlink(a.id, b.id)
        let fromA = await memory.neighbours(of: [a.id])
        XCTAssertNil(fromA[b.id])
    }

    func testSelfLinkIsIgnored() async throws {
        let database = try AppDatabase(inMemory: true)
        let memory = MemoryService(database: database)
        let a = try await memory.add("Одна запись", area: "fact")
        try await memory.link(a.id, a.id)
        let neighbours = await memory.neighbours(of: [a.id])
        XCTAssertTrue(neighbours.isEmpty)
    }

    /// R48: a replacement writes a graph edge automatically, and the search walk does not
    /// follow that edge back to the outdated row.
    func testSupersedesIsWrittenAndNotTraversed() async throws {
        let database = try AppDatabase(inMemory: true)
        let memory = MemoryService(database: database)
        let old = try await memory.add("Сервер живёт на старом адресе", area: "fact")
        let new = try await memory.add(
            "Сервер живёт на новом адресе", area: "fact", supersedesID: old.id
        )

        let traversed = await memory.neighbours(of: [new.id])
        XCTAssertNil(traversed[old.id], "supersedes не обходится")
        let all = await memory.neighbours(of: [new.id], excluding: [])
        XCTAssertEqual(all[old.id], new.id, "связь должна быть записана в граф")

        let hits = try await memory.search("сервер")
        XCTAssertTrue(hits.contains { $0.id == new.id })
        XCTAssertFalse(hits.contains { $0.id == old.id }, "устаревшая запись не возвращается")
    }

    /// R48: a direct word match pulls in one linked neighbour, even when the query words
    /// do not appear in that neighbour at all.
    func testSearchWalksOneLinkHop() async throws {
        let database = try AppDatabase(inMemory: true)
        let memory = MemoryService(database: database)
        let seed = try await memory.add("Ключ лежит в сейфе", area: "fact")
        let neighbour = try await memory.add("Код сейфа 1234", area: "fact")
        try await memory.link(seed.id, neighbour.id, relation: MemoryRelation.related.rawValue)

        let hits = try await memory.search("сейфе")

        XCTAssertEqual(hits.first?.id, seed.id, "прямое совпадение остаётся первым")
        XCTAssertTrue(hits.contains { $0.id == neighbour.id }, "сосед подтягивается по связи")
        let seedScore = try XCTUnwrap(hits.first { $0.id == seed.id }?.score)
        let neighbourScore = try XCTUnwrap(hits.first { $0.id == neighbour.id }?.score)
        XCTAssertLessThan(neighbourScore, seedScore, "связь слабее прямого совпадения")
    }

    /// R48: only one hop. A neighbour of a neighbour would be noise on a small base.
    func testSearchDoesNotWalkTwoHops() async throws {
        let database = try AppDatabase(inMemory: true)
        let memory = MemoryService(database: database)
        let seed = try await memory.add("Ключ лежит в сейфе", area: "fact")
        let neighbour = try await memory.add("Код сейфа 1234", area: "fact")
        let far = try await memory.add("Запасной код в ящике", area: "fact")
        try await memory.link(seed.id, neighbour.id, relation: MemoryRelation.related.rawValue)
        try await memory.link(neighbour.id, far.id, relation: MemoryRelation.related.rawValue)

        let hits = try await memory.search("сейфе")

        XCTAssertTrue(hits.contains { $0.id == neighbour.id })
        XCTAssertFalse(hits.contains { $0.id == far.id }, "второй шаг не обходится")
    }

    func testUnknownRelationIsRejected() async throws {
        let database = try AppDatabase(inMemory: true)
        let memory = MemoryService(database: database)
        let a = try await memory.add("Первая запись", area: "fact")
        let b = try await memory.add("Вторая запись", area: "fact")

        do {
            try await memory.link(a.id, b.id, relation: "enemy")
            XCTFail("неизвестная связь не должна попадать в граф")
        } catch {}
    }

    func testVocabularyAcceptsEveryDocumentedRelation() async throws {
        let database = try AppDatabase(inMemory: true)
        let memory = MemoryService(database: database)
        let a = try await memory.add("Первая запись", area: "fact")
        let b = try await memory.add("Вторая запись", area: "fact")

        for relation in MemoryRelation.allCases {
            try await memory.link(a.id, b.id, relation: relation.rawValue)
            try await memory.unlink(a.id, b.id)
        }
    }
}
