import Foundation

/// R65: one envelope decides whether a request may be sent. It includes the tool
/// catalog, system prompt, history, images and an output reserve, so an overflow is
/// caught before the provider sees it.
enum RequestBudgetError: LocalizedError, Sendable, Equatable {
    case overflow(stage: String, estimated: Int, limit: Int)

    var errorDescription: String? {
        switch self {
        case .overflow(let stage, let estimated, let limit):
            return "Запрос не отправлен (\(stage)): оценка \(estimated) токенов при "
                + "лимите \(limit). Уменьши вложение, историю или набор инструментов."
        }
    }
}

/// R65: the last estimate of the body actually sent, for the UI. Provider usage stays a
/// separate measurement.
final class EnvelopeStats: @unchecked Sendable {
    struct Snapshot: Sendable, Equatable {
        var estimated = 0
        var limit = 0
        var model = ""
        var at: Date?
    }

    private let lock = NSLock()
    private var snapshot = Snapshot()

    func update(estimated: Int, limit: Int, model: String, at: Date = Date()) {
        lock.lock(); defer { lock.unlock() }
        snapshot = Snapshot(estimated: estimated, limit: limit, model: model, at: at)
    }

    func current() -> Snapshot {
        lock.lock(); defer { lock.unlock() }
        return snapshot
    }
}

enum RequestBudget {
    /// Room for the answer is not the same number as the context window.
    static func usableInput(for provider: ProviderModel) -> Int {
        ContextComposer().budget(for: provider.contextWindow, thresholdPercent: 100).usable
    }

    /// A small margin for the unknown tokenizer. The provider's measured usage remains a
    /// separate number; this one only decides whether to send.
    static func margin(for usable: Int) -> Int {
        max(256, usable / 100)
    }

    @discardableResult
    static func check(
        messages: [ProviderMessage],
        schemas: [ProviderToolSchema],
        provider: ProviderModel,
        stage: String
    ) throws -> Int {
        let estimate = AgentLoop.estimateTokens(messages: messages, schemas: schemas)
        let usable = usableInput(for: provider)
        let limit = max(0, usable - margin(for: usable))
        guard estimate <= limit else {
            throw RequestBudgetError.overflow(stage: stage, estimated: estimate, limit: limit)
        }
        return estimate
    }

    @discardableResult
    static func check(
        prompt: String,
        provider: ProviderModel,
        stage: String
    ) throws -> Int {
        let estimate = TokenEstimator.jsonTokens(in: prompt)
        let usable = usableInput(for: provider)
        let limit = max(0, usable - margin(for: usable))
        guard estimate <= limit else {
            throw RequestBudgetError.overflow(stage: stage, estimated: estimate, limit: limit)
        }
        return estimate
    }
}
