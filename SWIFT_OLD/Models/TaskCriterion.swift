import Foundation

/// R68: a completion criterion and the evidence that actually verifies it. A model
/// cannot mark it verified; only a tool event or a person can.
struct TaskCriterion: Codable, Sendable, Equatable, Identifiable {
    enum Kind: String, Codable, Sendable {
        case fileChange = "file_change"
        case test
        case external
        case manual
    }

    var id: String
    var kind: Kind
    var description: String
    var required: Bool
    var evidence: String?
    var verifiedAt: String?
    var unavailable: Bool
}
