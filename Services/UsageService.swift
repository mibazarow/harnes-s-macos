import Foundation
import GRDB

/// Running token and money totals for the local install.
///
/// R56: unknown tariffs are counted, not added as zero. A total that hides unpriced
/// requests reads as "free" and that is a lie. Daily counters exist so a budget can be
/// checked before a request, including background ones.
actor UsageService {
    enum CostBasis: String, Sendable {
        /// Both input and output prices are configured.
        case known
        /// Only one side has a price; the number is a floor, not the bill.
        case estimated
        /// No price: the request is counted, the money is unknown.
        case unknown
    }

    struct Totals: Sendable, Equatable {
        var promptTokens = 0
        var completionTokens = 0
        var cachedTokens = 0
        var cost = 0.0
        var estimatedCost = 0.0
        var requests = 0
        var unpricedRequests = 0
    }

    struct Day: Sendable, Equatable {
        var day = ""
        var cost = 0.0
        var estimatedCost = 0.0
        var requests = 0
        var unpricedRequests = 0
    }

    struct Budget: Sendable, Equatable {
        var dailyCost: Double?
        var dailyCalls: Int?
    }

    private let database: AppDatabase
    private var cache: Totals?
    private var dayCache: Day?
    private var writeError: String?

    init(database: AppDatabase) {
        self.database = database
    }

    func totals() -> Totals {
        if let cache { return cache }
        let loaded: Totals = (try? database.queue.read { db -> Totals in
            Totals(
                promptTokens: Self.int(db, "usage.prompt_tokens"),
                completionTokens: Self.int(db, "usage.completion_tokens"),
                cachedTokens: Self.int(db, "usage.cached_tokens"),
                cost: Self.double(db, "usage.cost") ?? 0,
                estimatedCost: Self.double(db, "usage.estimated_cost") ?? 0,
                requests: Self.int(db, "usage.requests"),
                unpricedRequests: Self.int(db, "usage.unpriced_requests")
            )
        }) ?? Totals()
        cache = loaded
        return loaded
    }

    func day(_ now: Date = Date()) -> Day {
        let key = Self.dayKey(now)
        if let dayCache, dayCache.day == key { return dayCache }
        let stored = (try? database.queue.read { db -> (String?, Double, Double, Int, Int) in
            (
                try AppStateStore.read(db, key: "usage.day"),
                Self.double(db, "usage.day.cost") ?? 0,
                Self.double(db, "usage.day.estimated_cost") ?? 0,
                Self.int(db, "usage.day.requests"),
                Self.int(db, "usage.day.unpriced_requests")
            )
        }) ?? (nil, 0, 0, 0, 0)
        // A new day starts at zero; the lifetime totals stay untouched.
        let loaded = stored.0 == key
            ? Day(day: key, cost: stored.1, estimatedCost: stored.2,
                  requests: stored.3, unpricedRequests: stored.4)
            : Day(day: key)
        dayCache = loaded
        return loaded
    }

    /// Adds one request. `cost` is nil when the provider has no prices configured; the
    /// request is then counted as unpriced instead of being added as a free one.
    @discardableResult
    func add(
        promptTokens: Int,
        completionTokens: Int,
        cachedTokens: Int,
        cost: Double?,
        basis: CostBasis? = nil,
        now: Date = Date()
    ) -> Totals {
        let basis = basis ?? (cost == nil ? .unknown : .known)
        var current = totals()
        current.promptTokens += max(promptTokens, 0)
        current.completionTokens += max(completionTokens, 0)
        current.cachedTokens += max(cachedTokens, 0)
        current.requests += 1
        switch basis {
        case .known:
            current.cost += max(cost ?? 0, 0)
        case .estimated:
            current.estimatedCost += max(cost ?? 0, 0)
        case .unknown:
            current.unpricedRequests += 1
        }
        cache = current

        var today = day(now)
        if today.day != Self.dayKey(now) { today = Day(day: Self.dayKey(now)) }
        today.requests += 1
        switch basis {
        case .known: today.cost += max(cost ?? 0, 0)
        case .estimated: today.estimatedCost += max(cost ?? 0, 0)
        case .unknown: today.unpricedRequests += 1
        }
        dayCache = today

        let snapshot = current
        let snapshotDay = today
        do {
            try database.queue.write { db in
                try Self.set(db, "usage.prompt_tokens", String(snapshot.promptTokens))
                try Self.set(db, "usage.completion_tokens", String(snapshot.completionTokens))
                try Self.set(db, "usage.cached_tokens", String(snapshot.cachedTokens))
                try Self.set(db, "usage.cost", String(snapshot.cost))
                try Self.set(db, "usage.estimated_cost", String(snapshot.estimatedCost))
                try Self.set(db, "usage.requests", String(snapshot.requests))
                try Self.set(db, "usage.unpriced_requests", String(snapshot.unpricedRequests))
                try Self.set(db, "usage.day", snapshotDay.day)
                try Self.set(db, "usage.day.cost", String(snapshotDay.cost))
                try Self.set(db, "usage.day.estimated_cost", String(snapshotDay.estimatedCost))
                try Self.set(db, "usage.day.requests", String(snapshotDay.requests))
                try Self.set(db, "usage.day.unpriced_requests", String(snapshotDay.unpricedRequests))
            }
            writeError = nil
        } catch {
            // R56: the numbers stay visible in this session, but the failure is not
            // reported as a successful write.
            writeError = "Не удалось сохранить учёт: \(error.localizedDescription)"
        }
        return current
    }

    /// R56: the caller can show degradation without stopping a read-only answer.
    func persistenceError() -> String? { writeError }

    /// How much of the accounting has a real tariff. `1.0` means every request was priced.
    func coverage(_ totals: Totals) -> Double {
        guard totals.requests > 0 else { return 1 }
        return Double(totals.requests - totals.unpricedRequests) / Double(totals.requests)
    }

    // MARK: - Budget

    func budget() -> Budget {
        (try? database.queue.read { db in
            Budget(
                dailyCost: Self.double(db, "usage.budget.daily_cost"),
                dailyCalls: (try? AppStateStore.read(db, key: "usage.budget.daily_calls"))
                    .flatMap { $0 }.flatMap { Int($0) }
            )
        }) ?? Budget(dailyCost: nil, dailyCalls: nil)
    }

    func setBudget(_ budget: Budget) throws {
        try database.queue.write { db in
            if let cost = budget.dailyCost {
                try Self.set(db, "usage.budget.daily_cost", String(cost))
            } else {
                try AppStateStore.delete(db, key: "usage.budget.daily_cost")
            }
            if let calls = budget.dailyCalls {
                try Self.set(db, "usage.budget.daily_calls", String(calls))
            } else {
                try AppStateStore.delete(db, key: "usage.budget.daily_calls")
            }
        }
    }

    enum BudgetDecision: Sendable, Equatable {
        case allowed
        case denied(String)
        /// No money cap can be honoured without a tariff, so calls are capped instead.
        case unknownTariff(callsLeft: Int?)
    }

    /// Checked before an LLM call, including compaction and background work. A known
    /// daily cost is compared with the day's spend; without prices the call cap applies.
    func checkBudget(now: Date = Date()) -> BudgetDecision {
        let budget = budget()
        let today = day(now)
        if let callLimit = budget.dailyCalls, today.requests >= callLimit {
            return .denied("Дневной лимит вызовов исчерпан: \(today.requests)/\(callLimit).")
        }
        guard let costLimit = budget.dailyCost else { return .allowed }
        if today.unpricedRequests > 0 {
            let left = budget.dailyCalls.map { max(0, $0 - today.requests) }
            return .unknownTariff(callsLeft: left)
        }
        let spent = today.cost + today.estimatedCost
        if spent >= costLimit {
            return .denied(
                "Дневной бюджет исчерпан: \(String(format: "%.4f", spent)) из "
                    + "\(String(format: "%.4f", costLimit))."
            )
        }
        return .allowed
    }

    /// Cost of one request in the provider's currency, or nil when no price is set.
    ///
    /// Prices are per million tokens. Cached prompt tokens are charged at the input
    /// price too: providers discount them differently and guessing a discount would
    /// make the number wrong in a way nobody can check.
    static func cost(
        promptTokens: Int,
        completionTokens: Int,
        inputPrice: Double?,
        outputPrice: Double?
    ) -> Double? {
        guard inputPrice != nil || outputPrice != nil else { return nil }
        let input = Double(max(promptTokens, 0)) * (inputPrice ?? 0) / 1_000_000
        let output = Double(max(completionTokens, 0)) * (outputPrice ?? 0) / 1_000_000
        return input + output
    }

    static func basis(inputPrice: Double?, outputPrice: Double?) -> CostBasis {
        guard inputPrice != nil || outputPrice != nil else { return .unknown }
        return inputPrice != nil && outputPrice != nil ? .known : .estimated
    }

    // MARK: - app_state helpers

    private static func dayKey(_ date: Date) -> String {
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.dateFormat = "yyyy-MM-dd"
        return formatter.string(from: date)
    }

    private static func int(_ db: Database, _ key: String) -> Int {
        guard let raw = try? AppStateStore.read(db, key: key) else { return 0 }
        return Int(raw) ?? 0
    }

    private static func double(_ db: Database, _ key: String) -> Double? {
        guard let raw = try? AppStateStore.read(db, key: key), !raw.isEmpty else { return nil }
        return Double(raw)
    }

    private static func set(_ db: Database, _ key: String, _ value: String) throws {
        try AppStateStore.write(db, key: key, value: value)
    }
}
