import XCTest
@testable import Harness

/// R51: the optional LLM run. It is skipped unless a person explicitly provides an
/// OpenAI-compatible endpoint, so ordinary `xcodebuild test` stays offline. It runs the
/// same synthetic facts several times and records model, latency, tokens and cost; the
/// checks are programmatic (the cited marker must be present), not an LLM judge.
final class QualityLLMRunTests: XCTestCase {
    private var environment: [String: String] {
        ProcessInfo.processInfo.environment
    }

    func testOptInLLMRunOverSyntheticCorpus() async throws {
        try XCTSkipUnless(environment["HARNESS_QUALITY_LLM"] == "1",
                          "задай HARNESS_QUALITY_LLM=1 и endpoint, чтобы запустить LLM-прогон")
        let baseURL = try XCTUnwrap(environment["HARNESS_LLM_BASE_URL"])
        let model = try XCTUnwrap(environment["HARNESS_LLM_MODEL"])
        let apiKey = environment["HARNESS_LLM_API_KEY"] ?? ""
        let repeats = max(1, Int(environment["HARNESS_QUALITY_REPEATS"] ?? "2") ?? 2)

        let provider = ProviderModel(
            id: "quality", name: "quality", baseURL: baseURL, apiKey: apiKey,
            models: [model], defaultModel: model, contextWindow: 32_000
        )
        let corpus = """
        [A1] Портал «Альтера» деплоится через rsync по пятницам.
        [B1] Портал «Барбара» собирается через npm run check.
        [C1] Сервер Эта питается через ИБП APC.
        """
        let cases: [(question: String, marker: String)] = [
            ("Как деплоится Альтера? Ответь и укажи id источника.", "A1"),
            ("Чем запускаются тесты Барбары? Укажи id источника.", "B1"),
            ("Через какой ИБП питается Эта? Укажи id источника.", "C1")
        ]
        let inputPrice = Double(environment["HARNESS_LLM_INPUT_PRICE"] ?? "")
        let outputPrice = Double(environment["HARNESS_LLM_OUTPUT_PRICE"] ?? "")
        let client = ProviderClient()
        var totalInput = 0
        var totalOutput = 0
        var latencies: [Double] = []
        var report = "R51 LLM run model=\(model) base=\(baseURL) repeats=\(repeats)\n"

        for repeatIndex in 0..<repeats {
            for item in cases {
                let started = Date()
                var answer = ""
                var promptTokens = 0
                var completionTokens = 0
                let stream = client.stream(
                    provider: provider, model: model,
                    messages: [
                        .init(role: .system, content: "Отвечай только по данным;\n" + corpus),
                        .init(role: .user, content: item.question)
                    ]
                )
                for try await event in stream {
                    switch event {
                    case .delta(let text): answer += text
                    case .usage(let prompt, let completion, _, _):
                        promptTokens = prompt
                        completionTokens = completion
                    default: break
                    }
                }
                latencies.append(Date().timeIntervalSince(started) * 1_000)
                totalInput += promptTokens
                totalOutput += completionTokens
                XCTAssertTrue(answer.contains(item.marker),
                              "ответ должен ссылаться на \(item.marker): \(answer)")
                report += "  repeat=\(repeatIndex) marker=\(item.marker) "
                    + "in=\(promptTokens) out=\(completionTokens)\n"
            }
        }
        latencies.sort()
        let p50 = latencies[latencies.count / 2]
        let p95 = latencies[min(latencies.count - 1, Int(Double(latencies.count) * 0.95))]
        let cost = (Double(totalInput) * (inputPrice ?? 0)
            + Double(totalOutput) * (outputPrice ?? 0)) / 1_000_000
        report += String(
            format: "  totals in=%d out=%d cost=%.6f p50=%.0fms p95=%.0fms\n",
            totalInput, totalOutput, cost, p50, p95
        )
        print(report)
    }
}
