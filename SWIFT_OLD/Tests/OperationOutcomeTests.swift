import XCTest
@testable import Harness

/// R30.5 / R67: an operation that was sent but never answered is `unknown`, and repeating
/// it stays refused until a person reconciles the actual outcome.
final class OperationOutcomeTests: XCTestCase {
    private var database: AppDatabase!
    private var ledger: OperationLedger!

    override func setUpWithError() throws {
        database = try AppDatabase(inMemory: true)
        ledger = OperationLedger(database: database)
    }

    private func registry(operations: OperationLedger?) -> ToolRegistry {
        ToolRegistry(
            workspace: URL(fileURLWithPath: NSTemporaryDirectory()),
            operations: operations,
            memory: nil, embeddings: nil, secrets: nil, skills: nil, mcp: nil
        )
    }

    func testUnknownBlocksTheRepeatAndDoneDoesNot() async throws {
        let hash = OperationLedger.argsHash("restart-service", "60")
        guard case .allowed(let id) = try await ledger.claim(tool: "bash", argsHash: hash) else {
            return XCTFail("первый claim должен пройти")
        }
        try await ledger.finish(id, outcome: .unknown)

        guard case .refused(let reason) = try await ledger.claim(tool: "bash", argsHash: hash) else {
            return XCTFail("повтор после unknown должен быть отклонён")
        }
        XCTAssertTrue(reason.contains("unknown"), reason)

        // A completed run is not a reconciliation: unknown has to be closed explicitly.
        do {
            try await ledger.finish(id, outcome: .done)
            XCTFail("finish не должен закрывать unknown")
        } catch {}

        try await ledger.reconcile(id, state: .succeeded, note: "проверено вручную")
        guard case .allowed = try await ledger.claim(tool: "bash", argsHash: hash) else {
            return XCTFail("после reconciliation повтор разрешён")
        }
    }

    func testDifferentArgumentsAreADifferentOperation() async throws {
        let first = OperationLedger.argsHash("a")
        let second = OperationLedger.argsHash("b")
        guard case .allowed(let id) = try await ledger.claim(tool: "bash", argsHash: first) else {
            return XCTFail()
        }
        try await ledger.finish(id, outcome: .unknown)

        guard case .allowed = try await ledger.claim(tool: "bash", argsHash: second) else {
            return XCTFail("другая команда не должна блокироваться")
        }
    }

    func testOldUnknownStillBlocksUntilReconciled() async throws {
        let hash = OperationLedger.argsHash("old")
        guard case .allowed(let id) = try await ledger.claim(tool: "bash", argsHash: hash) else {
            return XCTFail()
        }
        try await ledger.finish(id, outcome: .unknown)

        // R67: waiting is not evidence. The old ten-minute window let a lost side effect
        // be repeated by sleeping; unknown now blocks until someone checks the world.
        let old = Date().addingTimeInterval(-86_400).ISO8601Format()
        try await database.queue.write { db in
            try db.execute(sql: "UPDATE operations SET claimed_at = ? WHERE id = ?",
                           arguments: [old, id])
        }
        guard case .refused = try await ledger.claim(tool: "bash", argsHash: hash) else {
            return XCTFail("старый unknown обязан блокировать")
        }
        try await ledger.reconcile(id, state: .failed, note: "исход проверен")
        guard case .allowed = try await ledger.claim(tool: "bash", argsHash: hash) else {
            return XCTFail("после проверки повтор разрешён")
        }
    }

    func testPrepareAndRunBlockAConcurrentCopy() async throws {
        let hash = OperationLedger.identity(tool: "bash", argsHash: "same")
        guard case .allowed(let id) = try await ledger.claim(tool: "bash", argsHash: hash) else {
            return XCTFail()
        }
        guard case .refused(let prepared) = try await ledger.claim(
            tool: "bash", argsHash: hash
        ) else { return XCTFail("prepared обязан блокировать") }
        XCTAssertTrue(prepared.contains("выполняется"), prepared)

        try await ledger.markRunning(id)
        guard case .refused(let running) = try await ledger.claim(
            tool: "bash", argsHash: hash
        ) else { return XCTFail("running обязан блокировать") }
        XCTAssertTrue(running.contains("выполняется"), running)
    }

    func testInterruptedOperationBecomesUnknownOnRecovery() async throws {
        let hash = OperationLedger.identity(tool: "bash", argsHash: "crash")
        guard case .allowed(let id) = try await ledger.claim(tool: "bash", argsHash: hash) else {
            return XCTFail()
        }
        try await ledger.markRunning(id)

        let recovered = try await ledger.recoverInterrupted()
        XCTAssertEqual(recovered, 1)
        let state = try await ledger.state(of: id)
        XCTAssertEqual(state, .unknown)
        guard case .refused = try await ledger.claim(tool: "bash", argsHash: hash) else {
            return XCTFail("прерванная операция обязана блокировать")
        }
    }

    func testLegacyRowsAreMarkedAndNeverBlockANewClaim() async throws {
        try await database.queue.write { db in
            try db.execute(sql: """
                INSERT INTO operations (tool, args_hash, claimed_at, outcome, state,
                    hash_version)
                VALUES ('bash', ?, ?, 'unknown', 'legacy', 0)
                """, arguments: [
                    OperationLedger.argsHash("legacy"), Date().ISO8601Format()
                ])
        }
        // The old key was seeded per process, so it cannot be matched to a new identity.
        guard case .allowed = try await ledger.claim(
            tool: "bash", argsHash: OperationLedger.argsHash("legacy")
        ) else { return XCTFail("legacy-строки не должны блокировать новый формат") }

        let pending = try await ledger.pendingUnknown()
        XCTAssertTrue(pending.isEmpty, "legacy не выдаёт себя за проверяемую операцию")
    }

    func testIdentityIsStableAndWorkspaceScoped() {
        let first = OperationLedger.identity(
            tool: "bash", argsHash: "cmd", workspace: "/a", target: "t"
        )
        let same = OperationLedger.identity(
            tool: "bash", argsHash: "cmd", workspace: "/a", target: "t"
        )
        let other = OperationLedger.identity(
            tool: "bash", argsHash: "cmd", workspace: "/b", target: "t"
        )
        XCTAssertEqual(first, same)
        XCTAssertNotEqual(first, other)
        XCTAssertEqual(first.count, 64)
        XCTAssertTrue(first.allSatisfy { $0.isHexDigit })
    }

    func testTimedOutBashIsUnknownAndRepeatsAreRefused() async throws {
        let tools = registry(operations: ledger)
        let command = "sleep 5"

        do {
            _ = try await tools.runShell(["command": command, "timeout_ms": 1_000])
            XCTFail("таймаут должен вернуть ошибку")
        } catch {
            XCTAssertTrue(error.localizedDescription.contains("неизвестен"),
                          error.localizedDescription)
        }

        let second = try await tools.runShell(["command": command, "timeout_ms": 1_000])
        XCTAssertTrue(second.isError, second.output)
        XCTAssertTrue(second.output.contains("Повтор запрещён"), second.output)
    }

    func testSuccessfulBashIsRepeatable() async throws {
        let tools = registry(operations: ledger)
        let first = try await tools.runShell(["command": "echo hi"])
        XCTAssertFalse(first.isError, first.output)
        XCTAssertTrue(first.output.contains("hi"), first.output)

        let second = try await tools.runShell(["command": "echo hi"])
        XCTAssertFalse(second.isError, second.output)
    }

    func testExitCodeIsParsedFromTheHeader() {
        XCTAssertEqual(ToolRegistry.exitCode(of: "exit 0\nok"), 0)
        XCTAssertEqual(ToolRegistry.exitCode(of: "exit 2\nbad"), 2)
        XCTAssertEqual(ToolRegistry.exitCode(of: "no header"), 1)
    }
}
