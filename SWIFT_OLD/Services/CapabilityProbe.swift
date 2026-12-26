import Foundation

/// R79: small opt-in probes. They answer three questions and nothing else: does this
/// endpoint accept tools, does it accept an image, does it report usage? A failure is a
/// capability result, not a reason to retry forever.
struct CapabilityProbe: Sendable {
    let client = ProviderClient()

    func probe(provider: ProviderModel, model: String) async -> ProviderCapabilities {
        var caps = ProviderCapabilities(source: .probed,
                                        probedAt: ISO8601DateFormatter().string(from: Date()))
        let tool = ProviderToolSchema(
            name: "capability_probe",
            description: "Call with value ok.",
            parameters: ["type": AnySendable("object")]
        )
        var sawTool = false
        var sawUsage = false
        let stream = client.stream(
            provider: provider, model: model,
            messages: [.init(role: .user, content: "Call capability_probe with value ok.")],
            tools: [tool]
        )
        do {
            for try await event in stream {
                switch event {
                case .toolCall: sawTool = true
                case .usage: sawUsage = true
                default: break
                }
            }
        } catch {
            // Tool support is unknown on transport failure; keep nil, not false.
            caps.tools = nil
            caps.usage = nil
            return caps
        }
        caps.tools = sawTool
        caps.usage = sawUsage ? "openai" : "none"

        let tinyPNG = Data(base64Encoded: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAFgwJ/lY1kAAAAAElFTkSuQmCC")
        if let tinyPNG {
            let visionStream = client.stream(
                provider: provider, model: model,
                messages: [ProviderMessage(role: .user, content: "What is on this image?",
                                           images: [tinyPNG])]
            )
            do {
                for try await _ in visionStream {}
                caps.vision = true
            } catch {
                caps.vision = false
            }
        }
        return caps
    }
}
