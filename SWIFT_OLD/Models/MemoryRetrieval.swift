import Foundation

/// R58: what the automatic memory section actually did. A miss is not a suggestion from
/// the recent list, and an unavailable index is not an empty answer.
struct MemoryRetrieval: Sendable {
    enum Mode: String, Sendable {
        case query
        case lexicalFallback = "lexical_fallback"
        case unavailable
    }

    var items: [MemoryItem]
    var mode: Mode
    var reason: String
    /// Some sources (vectors/graph) were unavailable or timed out.
    var incomplete: Bool
    var scores: [Int64: Double]

    static func unavailable(_ reason: String) -> MemoryRetrieval {
        MemoryRetrieval(items: [], mode: .unavailable, reason: reason, incomplete: true,
                        scores: [:])
    }
}

struct MemoryQuerySection: Sendable {
    var items: [MemoryItem]
    var omittedByArea: [String: Int]
    var mode: MemoryRetrieval.Mode
    var reason: String
    var incomplete: Bool
    var sourceIDs: [Int64]
    var retrieval: MemoryRetrieval?

    var omitted: Int { omittedByArea.values.reduce(0, +) }
}
