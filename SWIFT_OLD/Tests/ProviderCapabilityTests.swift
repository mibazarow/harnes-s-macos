import XCTest
@testable import Harness

/// R79: capabilities belong to endpoint+model, probes are explicit, and an unsupported
/// tool catalog is not sent at all.
final class ProviderCapabilityTests: XCTestCase {
    func testCapabilitiesRoundTripAndEndpointChangeInvalidatesThem() async throws {
        let database = try AppDatabase(inMemory: true)
        let service = ProvidersService(database: database)
        var provider = ProviderModel(name: "Stub", baseURL: "http://127.0.0.1:1/v1",
                                     models: ["m"], defaultModel: "m")
        provider.capabilities["m"] = ProviderCapabilities(
            tools: false, vision: false, usage: "none", source: .manual
        )
        let saved = try await service.save(provider)
        let loaded = try await service.list().first { $0.id == saved.id }
        XCTAssertEqual(loaded?.capability(for: "m")?.tools, false)
        XCTAssertEqual(loaded?.capability(for: "m")?.source, .manual)
        XCTAssertFalse(loaded?.supportsTools(model: "m") ?? true)

        var moved = try XCTUnwrap(loaded)
        moved.baseURL = "http://127.0.0.1:2/v1"
        _ = try await service.save(moved)
        let after = try await service.list().first { $0.id == saved.id }
        XCTAssertTrue(after?.capabilities.isEmpty ?? false,
                      "смена endpoint инвалидирует probes")
    }

    func testProbeRecordsToolsVisionAndUsage() async throws {
        let server = try StubSSEServer(responses: [
            [
                #"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"capability_probe","arguments":"{\"value\":\"ok\"}"}}]}}]}"#,
                #"{"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":1}}"#,
                #"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#
            ],
            [
                #"{"choices":[{"delta":{"content":"белый пиксель"}}]}"#,
                #"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#
            ]
        ])
        try server.start()
        defer { server.stop() }
        let provider = ProviderModel(
            id: "p", name: "p", baseURL: server.baseURL, models: ["m"],
            defaultModel: "m", contextWindow: 128_000
        )
        let caps = await CapabilityProbe().probe(provider: provider, model: "m")
        XCTAssertEqual(caps.tools, true)
        XCTAssertEqual(caps.usage, "openai")
        XCTAssertEqual(caps.vision, true)
        XCTAssertEqual(caps.source, .probed)
        XCTAssertNotNil(caps.probedAt)
    }

    func testAgentLoopDoesNotSendToolsWhenCapabilitiesSayNo() async throws {
        let server = try StubSSEServer(chunks: [
            #"{"choices":[{"delta":{"content":"plain answer"}}]}"#,
            #"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#
        ])
        try server.start()
        defer { server.stop() }
        var provider = ProviderModel(
            id: "p", name: "p", baseURL: server.baseURL, models: ["m"],
            defaultModel: "m", contextWindow: 128_000
        )
        provider.capabilities["m"] = ProviderCapabilities(tools: false, source: .probed)
        let registry = ToolRegistry(
            workspace: URL(fileURLWithPath: NSTemporaryDirectory()),
            memory: nil, embeddings: nil, secrets: nil, skills: nil, mcp: nil
        )
        let loop = AgentLoop(provider: provider, model: "m", registry: registry)
        for try await _ in loop.run(history: [.init(role: .user, content: "hi")]) {}
        let body = try XCTUnwrap(server.bodies.first)
        XCTAssertFalse(body.contains("\"tools\""), "tools не должны уходить без поддержки")
    }
}
