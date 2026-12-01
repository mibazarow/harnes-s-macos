import Foundation

struct HybridHit: Sendable {
    let item: MemoryItem
    let score: Double
    let lexicalRank: Int?
    let semanticScore: Double?
}

/// Weighted fusion of the lexical and semantic result lists.
///
/// The old code used Reciprocal Rank Fusion with equal weights, so one good semantic
/// guess could outrank an exact word match. Here lexical keeps the majority of the
/// weight, and semantic is an addition. With no vectors at all the lexical map is
/// returned unchanged — not scaled, not reordered (P31).
enum HybridFusion {
    static let lexicalWeight = 0.7
    static let semanticWeight = 0.3

    static func fuse(
        lexical: [Int64: Double],
        semantic: [Int64: Double]
    ) -> [Int64: Double] {
        guard !semantic.isEmpty else { return lexical }
        var result = lexical.mapValues { $0 * lexicalWeight }
        for (id, score) in semantic {
            result[id, default: 0] += max(score, 0) * semanticWeight
        }
        return result
    }
}

/// Combines FTS and vector similarity.
///
/// Degrades to lexical-only when the embedding model is missing, the query cannot be
/// embedded, or no stored vector matches. The reason is logged once per search so a
/// silent fallback is visible instead of guessed (P31).
struct HybridSearch {
    /// R48: the one-hop graph walk now lives in `MemoryService.search`, so a linked fact
    /// arrives with `linkWeight` of its seed's score before fusion. Kept as an alias for
    /// callers that describe the coefficient.
    static let linkWeight = MemoryService.linkWeight

    let memory: MemoryService
    let embeddings: EmbeddingsService
    var label: String = "hybrid_search"
    var log: (@Sendable (String) -> Void)? = nil

    enum Mode: String, Sendable {
        case hybrid
        case lexicalOnly = "lexical_only"
    }

    struct Outcome: Sendable {
        let hits: [HybridHit]
        let mode: Mode
        let reason: String?
    }

    static func mode(hasQueryVector: Bool, semanticCount: Int) -> (Mode, String?) {
        if !hasQueryVector { return (.lexicalOnly, "no_query_vector") }
        if semanticCount == 0 { return (.lexicalOnly, "no_vectors") }
        return (.hybrid, nil)
    }

    func search(_ query: String, limit: Int = 10) async -> [HybridHit] {
        await searchDetailed(query, limit: limit).hits
    }

    func searchDetailed(_ query: String, limit: Int = 10) async -> Outcome {
        let lexical = (try? await memory.search(query, limit: limit * 2)) ?? []

        var semantic: [(id: Int64, score: Double)] = []
        var hasQueryVector = false
        if let queryVector = await embeddings.queryVector(query) {
            hasQueryVector = true
            let matches = (try? await embeddings.bestMatches(
                refKind: "memory",
                query: queryVector.values,
                limit: limit * 2
            )) ?? []
            semantic = matches.compactMap { match in
                guard let id = Int64(match.refID) else { return nil }
                return (id, match.score)
            }
        }

        let (mode, reason) = Self.mode(
            hasQueryVector: hasQueryVector, semanticCount: semantic.count
        )
        let lexicalRank = Dictionary(uniqueKeysWithValues: lexical.enumerated().map { ($1.id, $0) })
        let lexicalScores = Dictionary(uniqueKeysWithValues: lexical.map { ($0.id, $0.score ?? 0) })
        let semanticScore = Dictionary(uniqueKeysWithValues: semantic.map { ($0.id, $0.score) })
        // R48: `memory.search` already walks one graph hop, so the lexical side brings
        // linked facts in; fusing it once here is enough.
        let fused = HybridFusion.fuse(lexical: lexicalScores, semantic: semanticScore)

        var resolved: [Int64: MemoryItem] = Dictionary(
            uniqueKeysWithValues: lexical.map { ($0.id, $0) }
        )
        let missing = fused.keys.filter { resolved[$0] == nil }
        if !missing.isEmpty {
            resolved.merge(await memory.items(ids: Array(missing))) { first, _ in first }
        }

        let hits = fused.compactMap { id, score -> HybridHit? in
            guard let item = resolved[id] else { return nil }
            return HybridHit(
                item: item,
                score: score,
                lexicalRank: lexicalRank[id],
                semanticScore: semanticScore[id]
            )
        }
        .sorted { $0.score > $1.score }
        .prefix(limit)
        .map { $0 }

        // B7: `hits_used` is what the caller actually gets back, after fusion and the
        // limit. Without it "search found nothing" and "search found records the agent
        // then ignored" look the same in the log.
        if mode == .lexicalOnly {
            log?("\(label) mode=\(mode.rawValue) reason=\(reason ?? "unknown") "
                + "lexical=\(lexical.count) hits_used=\(hits.count)")
        } else {
            log?("\(label) mode=hybrid lexical=\(lexical.count) semantic=\(semantic.count) "
                + "hits_used=\(hits.count)")
        }

        return Outcome(hits: hits, mode: mode, reason: reason)
    }
}
