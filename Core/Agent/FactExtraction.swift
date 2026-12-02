import CryptoKit
import Foundation

/// R31.3: before old messages are folded away, one bounded pass pulls durable facts out
/// of them into memory.
///
/// The summary keeps the shape of the work; it is a bad place for "the user's server is
/// on Ubuntu 24.04". Once the message is folded, that line is gone. The extractor reads
/// only what the user wrote — memory still grows from the user's own words (R30.2) — and
/// every candidate must carry a quote that is really in the source, or it is dropped.
enum FactExtraction {
    struct Source: Equatable, Sendable {
        let clientID: String
        let text: String
        /// Character offset of `text` inside the original message (0 for whole messages).
        var offset: Int = 0
    }

    struct Candidate: Equatable, Sendable {
        let content: String
        let quote: String
        let area: String
        /// R59: server-side provenance, never taken from the model.
        var sourceClientID: String? = nil
        var quoteStart: Int? = nil
        var quoteEnd: Int? = nil
        var quoteHash: String? = nil
    }

    /// Enough to keep the useful lines; more than this from one fold is noise.
    static let maxCandidates = 8
    /// The request must stay small even when the folded range is huge.
    static let maxSourceChars = 20_000
    static let maxContentChars = 400
    static let maxQuoteChars = 300

    static let systemPrompt = """
    Ты извлекаешь устойчивые факты из слов пользователя. Ответ — только JSON-массив.
    Каждый элемент: {"content":"...","quote":"...","area":"..."}.
    area — одно из: fact, preferences, people, routines, lessons, decision.
    content — короткий факт о пользователе, его машине, проектах или договорённостях.
    quote — дословная фраза из текста пользователя, из которой этот факт следует.
    Пропускай задачи, вопросы, планы на один раз и всё, что сказал не пользователь.
    Если устойчивых фактов нет, верни [].
    """

    static func userPrompt(transcript: String) -> String {
        """
        Текст пользователя:

        \(String(transcript.prefix(maxSourceChars)))
        """
    }

    /// Tolerant parse: a model that wraps the array in prose is still read; anything
    /// unparsable yields no candidates, never a crash.
    static func parse(_ raw: String) -> [Candidate] {
        guard let start = raw.firstIndex(of: "["),
              let end = raw.lastIndex(of: "]"), start < end,
              let data = String(raw[start...end]).data(using: .utf8),
              let list = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]] else {
            return []
        }
        let allowedAreas: Set<String> = [
            "fact", "preferences", "people", "routines", "lessons", "decision"
        ]
        return list.compactMap { object in
            guard let content = (object["content"] as? String)?
                .trimmingCharacters(in: .whitespacesAndNewlines), !content.isEmpty else { return nil }
            let quote = ((object["quote"] as? String) ?? "")
                .trimmingCharacters(in: .whitespacesAndNewlines)
            guard !quote.isEmpty else { return nil }
            let rawArea = (object["area"] as? String)?.lowercased() ?? "fact"
            let area = allowedAreas.contains(rawArea) ? rawArea : "fact"
            return Candidate(
                content: String(content.prefix(maxContentChars)),
                quote: String(quote.prefix(maxQuoteChars)),
                area: area
            )
        }
    }

    /// A candidate is accepted only when its quote is really in what the user wrote.
    /// The same check the memory tool applies to a manual save, so a hallucinated fact
    /// cannot enter memory through compaction.
    static func verified(_ candidates: [Candidate], against sources: [String]) -> [Candidate] {
        verified(candidates, against: sources.map { Source(clientID: "", text: $0) })
    }

    /// R59: the server, not the model, resolves the quote to a source message and an
    /// offset. A paraphrase that cannot be anchored is dropped rather than trusted.
    static func verified(_ candidates: [Candidate], against sources: [Source]) -> [Candidate] {
        var seen = Set<String>()
        var result: [Candidate] = []
        for candidate in candidates {
            let quote = candidate.quote.trimmingCharacters(in: .whitespacesAndNewlines)
            guard TrustCheck.plain(quote).count >= 4,
                  let anchored = anchor(quote, in: sources) else { continue }
            guard preservesMeaning(candidate) else { continue }
            let key = TrustCheck.plain(candidate.content)
            guard !seen.contains(key) else { continue }
            seen.insert(key)
            var verified = candidate
            verified.sourceClientID = anchored.source.clientID
            verified.quoteStart = anchored.start
            verified.quoteEnd = anchored.end
            verified.quoteHash = Self.hash(quote)
            result.append(verified)
            if result.count == maxCandidates { break }
        }
        return result
    }

    /// R59: a found quote is not a confirmed meaning. These are conservative guards for
    /// the cases that used to become an unconditional preference: negation, condition,
    /// someone else's words. A paraphrase that drops the marker is rejected; keeping the
    /// marker is accepted (and stays `extracted`, not `confirmed`).
    static func preservesMeaning(_ candidate: Candidate) -> Bool {
        let quote = TrustCheck.plain(candidate.quote)
        let content = TrustCheck.plain(candidate.content)
        let pairs: [(marker: String, subject: String)] = [
            ("не ", "не "),
            ("нет ", "нет "),
            ("никогда", "никогда"),
            ("если ", "если"),
            ("при условии", "при условии"),
            ("клиент", "клиент"),
            ("заказчик", "заказчик"),
            ("по словам", "по словам"),
            ("сказал", "сказал"),
            ("сказала", "сказала"),
            ("цитата", "цитата")
        ]
        for pair in pairs where quote.contains(pair.marker) {
            if !content.contains(pair.subject) { return false }
        }
        // Quoted speech that is presented as the user's own preference is the same trap.
        if quote.contains("«") || quote.contains("\"") {
            if !content.contains("цитат") && !content.contains("сказал")
                && !content.contains("по словам") { return false }
        }
        return true
    }

    private struct Anchor {
        let source: Source
        let start: Int
        let end: Int
    }

    private static func anchor(_ quote: String, in sources: [Source]) -> Anchor? {
        let needle = TrustCheck.plain(quote)
        for source in sources {
            guard TrustCheck.plain(source.text).contains(needle) else { continue }
            if let range = source.text.range(
                of: quote, options: [.caseInsensitive, .diacriticInsensitive]
            ) {
                let start = source.offset + source.text.distance(
                    from: source.text.startIndex, to: range.lowerBound
                )
                let end = start + source.text.distance(
                    from: range.lowerBound, to: range.upperBound
                )
                return Anchor(source: source, start: start, end: end)
            }
            // Normalized match without a raw range still proves the words exist; the
            // exact offsets are unknown, so keep the source and omit offsets.
            return Anchor(source: source, start: source.offset, end: source.offset)
        }
        return nil
    }

    static func hash(_ quote: String) -> String {
        SHA256.hash(data: Data(TrustCheck.plain(quote).utf8))
            .map { String(format: "%02x", $0) }.joined()
    }

    /// R59: a long fold is processed in batches; a fact after the first 20k characters is
    /// not lost just because the prompt was clipped.
    static func batches(_ sources: [Source], limit: Int = maxSourceChars) -> [[Source]] {
        var batches: [[Source]] = []
        var current: [Source] = []
        var used = 0
        for source in sources {
            var text = source.text
            var offset = source.offset
            while !text.isEmpty {
                let room = max(1, limit - used)
                let chunk = String(text.prefix(room))
                current.append(Source(clientID: source.clientID, text: chunk, offset: offset))
                used += chunk.count
                text.removeFirst(chunk.count)
                offset += chunk.count
                if used >= limit {
                    batches.append(current)
                    current = []
                    used = 0
                }
            }
        }
        if !current.isEmpty { batches.append(current) }
        return batches
    }

    /// Memory `kind` stays the coarse axis it was; `area` carries the finer one.
    static func kind(for area: String) -> String {
        switch area {
        case "preferences": "preference"
        case "lessons": "lesson"
        case "people": "person"
        case "routines": "routine"
        case "decision": "decision"
        default: "fact"
        }
    }

    /// Only user messages: assistant prose and tool output are not the user's words.
    static func userText(from messages: [ContextMessage]) -> [String] {
        messages
            .filter { $0.role == "user" }
            .map {
                UntrustedContent.withoutUntrusted($0.text)
                    .trimmingCharacters(in: .whitespacesAndNewlines)
            }
            .filter { $0.count >= 8 }
    }
}

/// One request, one answer. Kept separate from the parsing so the rules are testable
/// without a provider.
struct FactExtractor: Sendable {
    var client = ProviderClient()

    func extract(
        messages: [ContextMessage],
        sourceIDs: [Int: String] = [:],
        provider: ProviderModel,
        model: String,
        usage: UsageService? = nil
    ) async throws -> [FactExtraction.Candidate] {
        let sources = messages
            .filter { $0.role == "user" }
            .map { message in
                FactExtraction.Source(
                    clientID: sourceIDs[message.id] ?? "message-\(message.id)",
                    text: UntrustedContent.withoutUntrusted(message.text)
                        .trimmingCharacters(in: .whitespacesAndNewlines)
                )
            }
            .filter { $0.text.count >= 8 }
        guard !sources.isEmpty else { return [] }

        var all: [FactExtraction.Candidate] = []
        let seen = Set<String>()
        var seenContent = seen
        let overhead = 2_000
        let usable = RequestBudget.usableInput(for: provider) - overhead
        guard usable > 2_000 else {
            throw RequestBudgetError.overflow(
                stage: "extraction", estimated: overhead, limit: usable + overhead
            )
        }
        for batch in FactExtraction.batches(sources, limit: min(20_000, usable)) {
            try Task.checkCancellation()
            let transcript = batch.map { "[#\($0.clientID)] \($0.text)" }
                .joined(separator: "\n\n")
            let messages = [
                ProviderMessage(role: .system, content: FactExtraction.systemPrompt),
                ProviderMessage(
                    role: .user,
                    content: FactExtraction.userPrompt(transcript: transcript)
                )
            ]
            try RequestBudget.check(
                messages: messages, schemas: [], provider: provider, stage: "extraction"
            )
            let stream = client.stream(
                provider: provider, model: model, messages: messages
            )
            var text = ""
            var promptTokens = 0
            var completionTokens = 0
            for try await event in stream {
                switch event {
                case .delta(let chunk): text += chunk
                case .usage(let prompt, let completion, _, _):
                    promptTokens = prompt
                    completionTokens = completion
                default: break
                }
            }
            if let usage, promptTokens + completionTokens > 0 {
                await usage.add(
                    promptTokens: promptTokens, completionTokens: completionTokens,
                    cachedTokens: 0,
                    cost: UsageService.cost(
                        promptTokens: promptTokens, completionTokens: completionTokens,
                        inputPrice: provider.inputPrice, outputPrice: provider.outputPrice
                    ),
                    basis: UsageService.basis(
                        inputPrice: provider.inputPrice, outputPrice: provider.outputPrice
                    )
                )
            }
            let verified = FactExtraction.verified(
                FactExtraction.parse(text), against: batch
            )
            for candidate in verified where !seenContent.contains(
                TrustCheck.plain(candidate.content)
            ) {
                all.append(candidate)
                seenContent.insert(TrustCheck.plain(candidate.content))
                if all.count >= 32 { return all }
            }
        }
        return all
    }
}
