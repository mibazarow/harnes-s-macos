import XCTest
@testable import Harness

/// R31.3: facts are pulled from the user's words before the messages are folded, and a
/// fact whose quote is not in the source never reaches memory.
final class FactExtractionTests: XCTestCase {
    func testParseReadsTheJsonArray() {
        let raw = """
        Вот результат:
        [{"content":"Сервер на Ubuntu 24.04","quote":"сервер на убунту 24.04","area":"fact"},
         {"content":"Любит короткие ответы","quote":"пиши коротко","area":"preferences"}]
        """
        let parsed = FactExtraction.parse(raw)
        XCTAssertEqual(parsed.count, 2)
        XCTAssertEqual(parsed[0].area, "fact")
        XCTAssertEqual(parsed[1].area, "preferences")
    }

    func testParseRejectsBrokenJson() {
        XCTAssertTrue(FactExtraction.parse("не json").isEmpty)
        XCTAssertTrue(FactExtraction.parse("[]").isEmpty)
        XCTAssertTrue(FactExtraction.parse(#"[{"content":"без цитаты"}]"#).isEmpty)
    }

    func testUnknownAreaFallsBackToFact() {
        let parsed = FactExtraction.parse(
            #"[{"content":"Факт","quote":"факт","area":"nonsense"}]"#
        )
        XCTAssertEqual(parsed.first?.area, "fact")
    }

    func testHallucinatedQuoteIsDropped() {
        let candidates = [
            FactExtraction.Candidate(content: "Живёт в Москве", quote: "я живу в москве", area: "fact"),
            FactExtraction.Candidate(content: "Любит кофе", quote: "я обожаю кофе", area: "fact")
        ]
        let kept = FactExtraction.verified(candidates, against: ["Я живу в Москве, работаю удалённо."])
        XCTAssertEqual(kept.map(\.content), ["Живёт в Москве"])
    }

    func testDuplicatesCollapse() {
        let candidates = [
            FactExtraction.Candidate(content: "Сервер на Ubuntu", quote: "сервер на убунту", area: "fact"),
            FactExtraction.Candidate(content: "сервер на ubuntu", quote: "сервер на убунту", area: "fact")
        ]
        let kept = FactExtraction.verified(candidates, against: ["сервер на убунту"])
        XCTAssertEqual(kept.count, 1)
    }

    func testCapIsRespected() {
        let source = (0..<20).map { "факт номер \($0)" }.joined(separator: ". ")
        let candidates = (0..<20).map { index in
            FactExtraction.Candidate(
                content: "Факт \(index)", quote: "факт номер \(index)", area: "fact"
            )
        }
        let kept = FactExtraction.verified(candidates, against: [source])
        XCTAssertEqual(kept.count, FactExtraction.maxCandidates)
    }

    func testOnlyUserMessagesAreRead() {
        let messages = [
            ContextMessage(id: 0, role: "system", text: "ты ассистент, и это не слова пользователя"),
            ContextMessage(id: 1, role: "assistant", text: "я думаю, пользователь живёт в Москве"),
            ContextMessage(id: 2, role: "user", text: "я живу в Москве")
        ]
        XCTAssertEqual(FactExtraction.userText(from: messages), ["я живу в Москве"])
    }

    func testKindFollowsArea() {
        XCTAssertEqual(FactExtraction.kind(for: "preferences"), "preference")
        XCTAssertEqual(FactExtraction.kind(for: "lessons"), "lesson")
        XCTAssertEqual(FactExtraction.kind(for: "fact"), "fact")
        XCTAssertEqual(FactExtraction.kind(for: "people"), "person")
    }

    func testVerifiedQuoteCarriesServerProvenance() {
        let source = FactExtraction.Source(
            clientID: "message-42", text: "Я живу в Москве, работаю удалённо."
        )
        let kept = FactExtraction.verified(
            [FactExtraction.Candidate(content: "Живёт в Москве",
                                      quote: "живу в Москве", area: "fact")],
            against: [source]
        )
        let fact = try? XCTUnwrap(kept.first)
        XCTAssertEqual(fact?.sourceClientID, "message-42")
        XCTAssertNotNil(fact?.quoteStart)
        XCTAssertNotNil(fact?.quoteEnd)
        XCTAssertEqual(fact?.quoteHash, FactExtraction.hash("живу в Москве"))
        XCTAssertGreaterThan(fact?.quoteEnd ?? 0, fact?.quoteStart ?? 0)
    }

    func testUnanchoredParaphraseIsDropped() {
        let source = FactExtraction.Source(clientID: "m", text: "Я не использую Docker.")
        let kept = FactExtraction.verified(
            [FactExtraction.Candidate(content: "Пользователь любит Docker",
                                      quote: "пользователь любит docker", area: "preferences")],
            against: [source]
        )
        XCTAssertTrue(kept.isEmpty, "цитаты, которой нет в источнике, не существует")
    }

    func testNegationConditionAndThirdPartyAreNotTurnedIntoPreferences() {
        let sources = [
            FactExtraction.Source(clientID: "m", text: "Я не использую Docker."),
            FactExtraction.Source(clientID: "m", text: "Если перенесём на Ubuntu, будет проще."),
            FactExtraction.Source(clientID: "m", text: "Клиент сказал, что любит короткие ответы.")
        ]
        let claims = [
            FactExtraction.Candidate(content: "Использует Docker", quote: "не использую Docker", area: "preferences"),
            FactExtraction.Candidate(content: "Перейдёт на Ubuntu", quote: "если перенесём на Ubuntu", area: "fact"),
            FactExtraction.Candidate(content: "Любит короткие ответы", quote: "клиент сказал, что любит короткие ответы", area: "preferences")
        ]
        let kept = FactExtraction.verified(claims, against: sources)
        XCTAssertTrue(kept.isEmpty, "отрицание/условие/чужая речь не становятся предпочтением")
    }

    func testMarkerKeptInTheFactIsAccepted() {
        let source = FactExtraction.Source(clientID: "m", text: "Я не использую Docker.")
        let kept = FactExtraction.verified(
            [FactExtraction.Candidate(content: "Не использует Docker",
                                      quote: "не использую Docker", area: "preferences")],
            against: [source]
        )
        XCTAssertEqual(kept.count, 1)
    }

    func testLongSourceIsSplitIntoBatchesWithOffsets() {
        let source = FactExtraction.Source(
            clientID: "m", text: String(repeating: "а", count: 25_000)
        )
        let batches = FactExtraction.batches([source])
        XCTAssertEqual(batches.count, 2)
        XCTAssertEqual(batches[1].first?.offset, 20_000)
    }

    func testMoreThanEightFactsAndAFactAfterTwentyThousandCharacters() async throws {
        func sse(_ content: String) -> String {
            let payload: [String: Any] = [
                "choices": [["delta": ["content": content]]]
            ]
            let data = try! JSONSerialization.data(withJSONObject: payload)
            return String(decoding: data, as: UTF8.self)
        }
        func facts(_ prefix: String) -> String {
            let list = (0..<8).map { index in
                ["content": "\(prefix) факт \(index)",
                 "quote": "\(prefix) факт \(index)", "area": "fact"]
            }
            let data = try! JSONSerialization.data(withJSONObject: list)
            return String(decoding: data, as: UTF8.self)
        }
        let finish = #"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#
        let server = try StubSSEServer(responses: [
            [sse(facts("первый")), finish],
            [sse(facts("хвостовой")), finish]
        ])
        try server.start()
        defer { server.stop() }
        let provider = ProviderModel(
            id: "p", name: "stub", baseURL: server.baseURL, apiKey: "k",
            models: ["m"], defaultModel: "m", contextWindow: 128_000, isDefault: true
        )
        let first = (0..<8).map { "первый факт \($0)" }.joined(separator: ". ")
        let firstText = first + " " + String(repeating: "а", count: 18_500)
        let second = String(repeating: "б", count: 1_500)
            + (0..<8).map { ". хвостовой факт \($0)" }.joined()
        let candidates = try await FactExtractor().extract(
            messages: [
                ContextMessage(id: 0, role: "user", text: firstText),
                ContextMessage(id: 1, role: "user", text: second)
            ],
            sourceIDs: [0: "m1", 1: "m2"],
            provider: provider,
            model: "m"
        )
        XCTAssertEqual(candidates.count, 16, "больше восьми и хвост после 20k")
        XCTAssertTrue(candidates.contains { $0.sourceClientID == "m2" })
        XCTAssertTrue(candidates.contains { ($0.quoteStart ?? 0) >= 1_500 })
    }

    func testExtractionEndToEndSavesVerifiedFacts() async throws {
        let server = try StubSSEServer(chunks: [
            #"{"choices":[{"delta":{"content":"[{\"content\":\"Сервер на Ubuntu\",\"quote\":\"сервер на убунту\",\"area\":\"fact\"}]"}}]}"#,
            #"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#
        ])
        try server.start()
        defer { server.stop() }

        let provider = ProviderModel(
            id: "p", name: "stub", baseURL: server.baseURL, apiKey: "k",
            models: ["m"], defaultModel: "m", contextWindow: 128_000, isDefault: true
        )
        let candidates = try await FactExtractor().extract(
            messages: [ContextMessage(id: 0, role: "user", text: "сервер на убунту, запомни")],
            provider: provider,
            model: "m"
        )
        XCTAssertEqual(candidates.map(\.content), ["Сервер на Ubuntu"])
    }
}
