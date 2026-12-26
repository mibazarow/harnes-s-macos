import Foundation

/// R79: what a specific endpoint+model actually supports. `source` keeps declaration,
/// a human override and a probe apart — the UI must not present a guess as a fact.
struct ProviderCapabilities: Codable, Sendable, Equatable {
    enum Source: String, Codable, Sendable {
        case declared
        case manual
        case probed
    }

    var tools: Bool?
    var vision: Bool?
    var reasoning: Bool?
    var usage: String?
    var maxOutput: Int?
    var source: Source
    var probedAt: String?

    init(tools: Bool? = nil, vision: Bool? = nil, reasoning: Bool? = nil,
         usage: String? = nil, maxOutput: Int? = nil,
         source: Source = .declared, probedAt: String? = nil) {
        self.tools = tools
        self.vision = vision
        self.reasoning = reasoning
        self.usage = usage
        self.maxOutput = maxOutput
        self.source = source
        self.probedAt = probedAt
    }
}
