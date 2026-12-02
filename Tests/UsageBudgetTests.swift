import XCTest
import GRDB
@testable import Harness

/// R56: an unknown tariff is counted, not free; totals survive a restart; a budget is
/// checked before a call and does not pretend to cap money it cannot price.
final class UsageBudgetTests: XCTestCase {
    private var database: AppDatabase!
    private var usage: UsageService!

    override func setUp() async throws {
        database = try AppDatabase(inMemory: true)
        usage = UsageService(database: database)
    }

    func testUnknownTariffIsCountedNotZeroMoney() async {
        _ = await usage.add(promptTokens: 100, completionTokens: 20, cachedTokens: 0,
                            cost: nil, basis: .unknown)
        let totals = await usage.totals()
        XCTAssertEqual(totals.requests, 1)
        XCTAssertEqual(totals.unpricedRequests, 1)
        XCTAssertEqual(totals.cost, 0)
        let coverage = await usage.coverage(totals)
        XCTAssertEqual(coverage, 0, accuracy: 0.0001)
    }

    func testTotalsSurviveARestart() async {
        _ = await usage.add(promptTokens: 10, completionTokens: 5, cachedTokens: 0,
                            cost: 0.25, basis: .known)
        _ = await usage.add(promptTokens: 7, completionTokens: 3, cachedTokens: 0,
                            cost: nil, basis: .unknown)
        let restarted = UsageService(database: database)
        let totals = await restarted.totals()
        XCTAssertEqual(totals.promptTokens, 17)
        XCTAssertEqual(totals.completionTokens, 8)
        XCTAssertEqual(totals.cost, 0.25, accuracy: 0.000001)
        XCTAssertEqual(totals.unpricedRequests, 1)
        let coverage = await restarted.coverage(totals)
        XCTAssertEqual(coverage, 0.5, accuracy: 0.0001)
    }

    func testMetricsWriteFailureIsVisibleButTotalsStayUsable() async throws {
        try await database.queue.write { db in
            try db.execute(sql: "DROP TABLE app_state")
        }
        _ = await usage.add(promptTokens: 50, completionTokens: 10, cachedTokens: 0,
                            cost: 0.1, basis: .known)
        let error = await usage.persistenceError()
        XCTAssertNotNil(error, "отказ записи метрик не должен выглядеть успехом")
        let totals = await usage.totals()
        XCTAssertEqual(totals.promptTokens, 50)
        XCTAssertEqual(totals.cost, 0.1, accuracy: 0.000001)
    }

    func testDailyBudgetAndCallLimitBlockBeforeTheCall() async throws {
        try await usage.setBudget(.init(dailyCost: 1, dailyCalls: 5))
        _ = await usage.add(promptTokens: 10, completionTokens: 2, cachedTokens: 0,
                            cost: 1, basis: .known)
        let denied = await usage.checkBudget()
        guard case .denied(let reason) = denied else {
            return XCTFail("дневной бюджет должен блокировать")
        }
        XCTAssertTrue(reason.contains("бюджет"), reason)

        try await usage.setBudget(.init(dailyCost: nil, dailyCalls: 1))
        let calls = await usage.checkBudget()
        guard case .denied(let reason) = calls else {
            return XCTFail("лимит вызовов должен блокировать")
        }
        XCTAssertTrue(reason.contains("вызовов"), reason)
    }

    func testUnknownTariffWithCostBudgetFallsBackToCallCap() async throws {
        try await usage.setBudget(.init(dailyCost: 1, dailyCalls: 3))
        _ = await usage.add(promptTokens: 10, completionTokens: 2, cachedTokens: 0,
                            cost: nil, basis: .unknown)
        let decision = await usage.checkBudget()
        guard case .unknownTariff(let left) = decision else {
            return XCTFail("без тарифа денежный потолок не обещается")
        }
        XCTAssertEqual(left, 2)
    }

    func testNewDayResetsOnlyTheDayCounters() async throws {
        let noon = Date(timeIntervalSince1970: 1_790_000_000)
        _ = await usage.add(promptTokens: 10, completionTokens: 1, cachedTokens: 0,
                            cost: 2, basis: .known, now: noon)
        let nextDay = noon.addingTimeInterval(86_400)
        let day = await usage.day(nextDay)
        XCTAssertEqual(day.cost, 0)
        XCTAssertEqual(day.requests, 0)
        let totals = await usage.totals()
        XCTAssertEqual(totals.cost, 2, accuracy: 0.000001)
    }
}
