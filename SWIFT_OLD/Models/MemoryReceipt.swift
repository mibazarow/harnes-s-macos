import Foundation

/// R74: the selection receipt for one answer. It says what was sent to the model, not
/// what the model actually used: those are different claims.
struct MemoryReceipt: Codable, Sendable, Equatable {
    var included: [Int64]
    var queryIncluded: [Int64]
    var omitted: Int
    var mode: String
    var reason: String
    var incomplete: Bool

    var allIDs: [Int64] { Array(Set(included + queryIncluded)).sorted() }
}
