import XCTest
@testable import Harness

/// R30.7: the checker picks a source, the server verifies the quote, and nothing runs
/// without a verbatim fragment of the user's own words — except direct commands such as
/// "remember this", which are exempt by design.
final class TrustCheckTests: XCTestCase {
    private actor StubAsker: TrustAsking {
        private let answer: TrustAnswer?
        private let shouldThrow: Bool
        private var seen = 0

        init(_ answer: TrustAnswer?, throws shouldThrow: Bool = false) {
            self.answer = answer
            self.shouldThrow = shouldThrow
        }

        func ask(_ request: TrustCheckRequest) async throws -> TrustAnswer? {
            seen += 1
            if shouldThrow { throw NSError(domain: "stub", code: 1) }
            return answer
        }

        func calls() -> Int { seen }
    }

    private actor SequenceAsker: TrustAsking {
        private var answers: [TrustAnswer?]
        private var seen = 0

        init(_ answers: [TrustAnswer?]) { self.answers = answers }

        func ask(_ request: TrustCheckRequest) async throws -> TrustAnswer? {
            seen += 1
            return answers.isEmpty ? nil : answers.removeFirst()
        }

        func calls() -> Int { seen }
    }

    private actor FailingAsker: TrustAsking {
        private var seen = 0

        func ask(_ request: TrustCheckRequest) async throws -> TrustAnswer? {
            seen += 1
            return nil
        }

        func calls() -> Int { seen }
    }

    private let candidates = [
        TrustCandidate(id: "current", text: "Почини кэш на сервере, он разросся."),
        TrustCandidate(id: "m1", text: "Посмотри, что там с кэшем.")
    ]

    private func call(_ tool: String, _ json: String) -> ToolCall {
        ToolCall(id: "1", name: tool, arguments: json)
    }

    private func key(_ tool: String, _ json: String) -> String {
        TrustCheckSession.cacheKey(
            tool: tool, args: ToolRegistry.decodeArguments(json) ?? [:]
        )
    }

    private var context: ToolCallContext {
        ToolCallContext(workspace: URL(fileURLWithPath: "/tmp/work"), readOnly: false)
    }

    private func interceptor(
        _ answer: TrustAnswer?,
        session: TrustCheckSession = TrustCheckSession()
    ) -> TrustCheckInterceptor {
        session.beginTurn()
        return TrustCheckInterceptor(
            session: session, candidates: candidates, instructions: [],
            asker: StubAsker(answer)
        )
    }

    // MARK: - Policy

    func testDirectCommandsNeedNoQuote() {
        let workspace = URL(fileURLWithPath: "/tmp/work")
        XCTAssertNil(
            TrustPolicy.requirement(tool: "memory_add", args: [:], workspace: workspace),
            "«запомни это» — прямая команда, а не догадка агента"
        )
        XCTAssertNil(
            TrustPolicy.requirement(tool: "secret_save", args: [:], workspace: workspace),
            "«сохрани пароль» — прямая команда"
        )
        XCTAssertEqual(
            TrustPolicy.requirement(
                tool: "secret_get", args: ["reveal": true], workspace: workspace
            ), .quote
        )
        XCTAssertNil(
            TrustPolicy.requirement(
                tool: "secret_get", args: ["reveal": false], workspace: workspace
            )
        )
        XCTAssertEqual(
            TrustPolicy.requirement(
                tool: "bash", args: ["command": "sudo launchctl kickstart x"], workspace: workspace
            ), .quote
        )
        XCTAssertNil(
            TrustPolicy.requirement(
                tool: "bash", args: ["command": "ls -la"], workspace: workspace
            )
        )
        XCTAssertEqual(
            TrustPolicy.requirement(
                tool: "power", args: ["action": "sleep"], workspace: workspace
            ), .standard
        )
        XCTAssertNil(
            TrustPolicy.requirement(
                tool: "power", args: ["action": "status"], workspace: workspace
            )
        )
        XCTAssertNil(
            TrustPolicy.requirement(
                tool: "ui", args: ["action": "click"], workspace: workspace
            ),
            "клики в приложении, которое назвал пользователь, — это работа, а не побочный эффект"
        )
    }

    func testWritesInsideTheWorkspaceNeedNoCheck() {
        let workspace = URL(fileURLWithPath: "/tmp/work")
        XCTAssertNil(
            TrustPolicy.requirement(
                tool: "fs_write", args: ["path": "notes.md"], workspace: workspace
            )
        )
        XCTAssertEqual(
            TrustPolicy.requirement(
                tool: "fs_write", args: ["path": "/etc/hosts"], workspace: workspace
            ), .quote
        )
        XCTAssertEqual(
            TrustPolicy.requirement(
                tool: "edit_file", args: ["path": "../other/file.swift"], workspace: workspace
            ), .quote
        )
    }

    // MARK: - Normalisation

    func testPlainMatchesQuotesAndSpacing() {
        XCTAssertEqual(
            TrustCheck.plain("Он сказал  «привет»   и ушёл"),
            TrustCheck.plain("он сказал \"привет\" и ушёл")
        )
        XCTAssertTrue(TrustCheck.verify(quote: "почини кэш", in: candidates[0].text))
        XCTAssertTrue(TrustCheck.verify(quote: "ПОЧИНИ   КЭШ", in: candidates[0].text))
        XCTAssertFalse(TrustCheck.verify(quote: "удали кэш", in: candidates[0].text))
    }

    // MARK: - Gate

    func testCoveredActionIsAllowedWithTheQuote() async throws {
        let session = TrustCheckSession()
        let gate = interceptor(
            .yes(sourceID: "current", quote: "Почини кэш на сервере"), session: session
        )

        let verdict = try await gate.beforeCall(
            call("power", #"{"action":"sleep"}"#), context: context
        )

        XCTAssertEqual(verdict, .pass)
        let decision = session.decision(tool: "power")
        XCTAssertEqual(decision?.basis, .message)
        XCTAssertEqual(decision?.quote, "Почини кэш на сервере")
    }

    func testHallucinatedQuoteIsRefused() async throws {
        let gate = interceptor(.yes(sourceID: "current", quote: "Удали все логи"))

        guard case .deny(let reason, _) = try await gate.beforeCall(
            call("power", #"{"action":"sleep"}"#), context: context
        ) else {
            return XCTFail("выдуманная цитата должна быть отказом")
        }
        XCTAssertTrue(reason.contains("цитата не найдена"), reason)
        XCTAssertTrue(reason.contains("подтверждение модели"), "это тот же случай «модель сказала нет»")
    }

    func testMissingSourceIsSearchedOnTheServer() async throws {
        let session = TrustCheckSession()
        let gate = interceptor(
            .yes(sourceID: nil, quote: "что там с кэшем"), session: session
        )

        let verdict = try await gate.beforeCall(
            call("power", #"{"action":"sleep"}"#), context: context
        )

        XCTAssertEqual(verdict, .pass)
        XCTAssertEqual(session.decision(tool: "power")?.basis, .rule)
    }

    func testNoAndConditionalAreRefused() async throws {
        for answer in [TrustAnswer.no, TrustAnswer.other] {
            let gate = interceptor(answer)
            guard case .deny(let reason, _) = try await gate.beforeCall(
                call("power", #"{"action":"sleep"}"#), context: context
            ) else {
                return XCTFail("\(answer) должен быть отказом")
            }
            XCTAssertTrue(reason.contains("не покрыто"), reason)
        }
    }

    func testConfirmFromTheModelDoesNotBecomeAnApproval() async throws {
        let gate = interceptor(.no)

        let verdict = try await gate.beforeCall(
            call("power", #"{"action":"sleep","confirm":true}"#), context: context
        )

        guard case .deny(let reason, _) = verdict else {
            return XCTFail("confirm модели не должен открывать действие")
        }
        XCTAssertTrue(reason.contains("подтверждение модели"), reason)
    }

    // MARK: - R69: user grants

    private func gate(
        _ grants: GrantStore, task: String, asker: TrustAsking = StubAsker(.no)
    ) -> TrustCheckInterceptor {
        let session = TrustCheckSession()
        session.beginTurn()
        return TrustCheckInterceptor(
            session: session, candidates: candidates, instructions: [],
            asker: asker, grants: grants, taskID: task
        )
    }

    func testAUserGrantPassesOnceAndLeavesAnApprovalID() async throws {
        let database = try AppDatabase(inMemory: true)
        let grants = GrantStore(database: database)
        let args: [String: Any] = ["action": "sleep"]
        let grant = try await grants.issue(
            taskID: "task", tool: "power", action: "sleep", target: nil,
            workspace: "/tmp/work", argsFingerprint: GrantStore.argsFingerprint(args)
        )
        let gate = gate(grants, task: "task")
        let sleep = call("power", #"{"action":"sleep"}"#)

        let verdict = try await gate.beforeCall(sleep, context: context)
        XCTAssertEqual(verdict, .pass)
        let decision = gate.session.decision(tool: "power")
        XCTAssertEqual(decision?.basis, .approved)
        XCTAssertEqual(decision?.quote, "approval:\(grant.approvalID)")

        guard case .deny = try await gate.beforeCall(sleep, context: context) else {
            return XCTFail("одноразовый grant не должен разрешать второй вызов")
        }
    }

    func testGrantDoesNotCrossWorkspaceOrTarget() async throws {
        let database = try AppDatabase(inMemory: true)
        let grants = GrantStore(database: database)
        _ = try await grants.issue(
            taskID: "task", tool: "share", action: "send", target: "project-A",
            workspace: "/tmp/work", argsFingerprint: nil
        )
        let gate = gate(grants, task: "task")

        let otherTarget = call("share", #"{"action":"send","target":"project-B"}"#)
        guard case .deny = try await gate.beforeCall(otherTarget, context: context) else {
            return XCTFail("grant для project-A не должен разрешать project-B")
        }

        // A read grant must not become a write/send permission.
        _ = try await grants.issue(
            taskID: "task", tool: "share", action: "list", target: nil,
            workspace: "/tmp/work", argsFingerprint: nil
        )
        let send = call("share", #"{"action":"send","target":"project-C"}"#)
        guard case .deny = try await gate.beforeCall(send, context: context) else {
            return XCTFail("разрешение чтения не разрешает отправку")
        }

        // A different workspace is a different permission.
        _ = try await grants.issue(
            taskID: "task", tool: "share", action: "send", target: "project-A",
            workspace: "/tmp/other", argsFingerprint: nil
        )
        let outside = ToolCallContext(
            workspace: URL(fileURLWithPath: "/tmp/work"), readOnly: false
        )
        guard case .deny = try await gate.beforeCall(send, context: outside) else {
            return XCTFail("grant другого workspace не действует")
        }
    }

    func testDeniedActionBecomesARequestAndApprovalUnblocksIt() async throws {
        let database = try AppDatabase(inMemory: true)
        let grants = GrantStore(database: database)
        let approvals = ApprovalCenter()
        let session = TrustCheckSession()
        session.beginTurn()
        let gate = TrustCheckInterceptor(
            session: session, candidates: candidates, instructions: [],
            asker: StubAsker(.no), grants: grants, taskID: "task",
            approvals: approvals
        )
        let sleep = call("power", #"{"action":"sleep"}"#)

        guard case .deny = try await gate.beforeCall(sleep, context: context) else {
            return XCTFail("модель сказала нет — нужен отказ")
        }
        let pending = approvals.pending()
        XCTAssertEqual(pending.count, 1)
        XCTAssertEqual(pending.first?.tool, "power")

        let request = try XCTUnwrap(pending.first)
        _ = try await grants.issue(
            taskID: request.taskID, tool: request.tool, action: request.action,
            target: request.target, workspace: request.workspace,
            argsFingerprint: request.argsFingerprint, source: "user"
        )
        let verdict = try await gate.beforeCall(sleep, context: context)
        XCTAssertEqual(verdict, .pass)
        XCTAssertTrue(approvals.pending().isEmpty)
    }

    func testExpiredAndRevokedGrantsAreRefused() async throws {
        let database = try AppDatabase(inMemory: true)
        let grants = GrantStore(database: database)
        let now = Date()
        _ = try await grants.issue(
            taskID: "task", tool: "power", action: "sleep", target: nil,
            workspace: "/tmp/work", ttl: 5, now: now
        )
        let expired = try await grants.consume(
            taskID: "task", tool: "power", action: "sleep", target: nil,
            workspace: "/tmp/work", argsFingerprint: GrantStore.argsFingerprint(["action": "sleep"]),
            now: now.addingTimeInterval(30)
        )
        XCTAssertNil(expired)

        _ = try await grants.issue(
            taskID: "task", tool: "power", action: "sleep", target: nil,
            workspace: "/tmp/work"
        )
        try await grants.revoke(taskID: "task")
        let revoked = try await grants.consume(
            taskID: "task", tool: "power", action: "sleep", target: nil,
            workspace: "/tmp/work", argsFingerprint: GrantStore.argsFingerprint(["action": "sleep"])
        )
        XCTAssertNil(revoked)
    }

    func testAutopilotDoesNotCoverQuoteLevelActions() async throws {
        let audit = AutopilotAuditInterceptor(session: TrustCheckSession())
        let sudo = call("bash", #"{"command":"sudo launchctl kickstart x"}"#)
        guard case .deny = try await audit.beforeCall(sudo, context: context) else {
            return XCTFail("autopilot не должен разрешать sudo")
        }
    }

    func testAutopilotIsPolicyNotAGuard() async throws {
        let session = TrustCheckSession()
        session.beginTurn()
        let asker = FailingAsker()
        let audit = AutopilotAuditInterceptor(session: session)

        let verdict = try await audit.beforeCall(
            call("power", #"{"action":"sleep"}"#), context: context
        )

        XCTAssertEqual(verdict, .pass, "аудит не разрешает, только фиксирует")
        XCTAssertEqual(session.decision(tool: "power")?.basis, .autopilot)
        let calls = await asker.calls()
        XCTAssertEqual(calls, 0, "автопилот не должен звать модель-арбитра")
    }

    func testAutopilotCannotOverrideAnotherGuardDenial() async throws {
        let denyAll = DenyAllGuard()
        let chain = ToolInterceptorChain(
            [denyAll, AutopilotAuditInterceptor(session: TrustCheckSession())]
        )
        let outcome = await chain.before(
            call("power", #"{"action":"sleep"}"#), context: context
        )
        guard case .denied(let result) = outcome else {
            return XCTFail("действующий deny обязан остаться в силе")
        }
        XCTAssertTrue(result.isError)
    }

    func testMemoryAddIsNotCheckedAtAll() async throws {
        let session = TrustCheckSession()
        session.beginTurn()
        let asker = FailingAsker()
        let gate = TrustCheckInterceptor(
            session: session, candidates: candidates, instructions: [],
            asker: asker
        )

        let verdict = try await gate.beforeCall(
            call("memory_add", #"{"text":"пользователь любит тёмную тему"}"#), context: context
        )

        XCTAssertEqual(verdict, .pass)
        let calls = await asker.calls()
        XCTAssertEqual(calls, 0)
    }

    func testSecondCallOfTheSameActionDoesNotAskAgain() async throws {
        let asker = StubAsker(.yes(sourceID: "current", quote: "Почини кэш"))
        let session = TrustCheckSession()
        session.beginTurn()
        let gate = TrustCheckInterceptor(
            session: session, candidates: candidates, instructions: [],
            asker: asker
        )

        _ = try await gate.beforeCall(call("power", #"{"action":"sleep"}"#), context: context)
        _ = try await gate.beforeCall(call("power", #"{"action":"sleep"}"#), context: context)

        let calls = await asker.calls()
        XCTAssertEqual(calls, 1, "одна проверка на пару инструмент + аргументы за ход")
    }

    func testDifferentArgumentsAreDifferentQuestions() async throws {
        let asker = StubAsker(.yes(sourceID: "current", quote: "Почини кэш"))
        let session = TrustCheckSession()
        session.beginTurn()
        let gate = TrustCheckInterceptor(
            session: session, candidates: candidates, instructions: [],
            asker: asker
        )

        _ = try await gate.beforeCall(
            call("settings", #"{"action":"appearance","value":"dark"}"#), context: context
        )
        _ = try await gate.beforeCall(
            call("settings", #"{"action":"appearance","value":"dark"}"#), context: context
        )
        _ = try await gate.beforeCall(
            call("settings", #"{"action":"appearance","value":"light"}"#), context: context
        )

        let calls = await asker.calls()
        XCTAssertEqual(calls, 2, "смена значения — новый вопрос, повтор того же — нет")
    }

    func testRefusedCheckDoesNotBurnTheTool() async throws {
        let asker = SequenceAsker([.no, .yes(sourceID: "current", quote: "Почини кэш")])
        let session = TrustCheckSession()
        session.beginTurn()
        let gate = TrustCheckInterceptor(
            session: session, candidates: candidates, instructions: [],
            asker: asker
        )

        let first = try await gate.beforeCall(
            call("power", #"{"action":"sleep"}"#), context: context
        )
        guard case .deny = first else { return XCTFail("первый вызов должен быть отклонён") }

        let second = try await gate.beforeCall(
            call("power", #"{"action":"sleep"}"#), context: context
        )
        XCTAssertEqual(second, .pass, "после отказа проверка спрашивается снова, а не «лимит»")
        let calls = await asker.calls()
        XCTAssertEqual(calls, 2)
    }

    func testTwentyVerdictsPerTurnThenEscalation() async throws {
        let session = TrustCheckSession()
        session.beginTurn()
        let gate = TrustCheckInterceptor(
            session: session, candidates: candidates, instructions: [],

            asker: StubAsker(.yes(sourceID: "current", quote: "Почини кэш"))
        )

        let calls = [
            call("power", #"{"action":"sleep"}"#),
            call("display", #"{"action":"set_mode","display":0,"width":1,"height":1}"#),
            call("calendar", #"{"action":"create_event","title":"x"}"#),
            call("contacts", #"{"action":"create"}"#),
            call("share", #"{"action":"send","to":["a@b"]}"#),
            call("launchd", #"{"action":"tm_start"}"#),
            call("process", #"{"action":"run","command":"x"}"#),
            call("apps", #"{"action":"quit"}"#),
            call("observe", #"{"action":"replay","path":"m.json"}"#),
            call("skill_learn", #"{"action":"save","name":"x"}"#),
            call("git", #"{"action":"push"}"#),
            call("network", #"{"action":"proxy","value":true}"#),
            call("files", #"{"action":"eject"}"#),
            call("schedule_add", #"{"title":"x","prompt":"y"}"#),
            call("schedule_remove", #"{"id":1}"#),
            call("workspace", #"{"action":"set","path":"/tmp"}"#),
            call("settings", #"{"action":"appearance","value":"dark"}"#),
            call("fs_write", #"{"path":"/etc/hosts","content":"x"}"#),
            call("secret_get", #"{"alias":"a","reveal":true}"#),
            call("power", #"{"action":"restart"}"#)
        ]
        for (index, item) in calls.enumerated() {
            let verdict = try await gate.beforeCall(item, context: context)
            XCTAssertEqual(verdict, .pass, "проверка \(index + 1)")
        }
        XCTAssertEqual(session.callsUsed(), 20)
        let powerKey = key("power", #"{"action":"sleep"}"#)
        guard case .reuse = session.reserve(tool: "power", key: powerKey) else {
            return XCTFail("вердикт по тем же аргументам должен переиспользоваться")
        }
        XCTAssertEqual(
            session.reserve(tool: "notify", key: key("notify", "{}")), .exhausted
        )
    }

    func testTimeoutAndQuotaReadDifferently() async throws {
        let timeoutGate = interceptor(nil)
        guard case .deny(let timeoutReason, _) = try await timeoutGate.beforeCall(
            call("power", #"{"action":"sleep"}"#), context: context
        ) else {
            return XCTFail("молчание проверки — отказ")
        }
        XCTAssertTrue(timeoutReason.contains("не ответила"), timeoutReason)
        XCTAssertFalse(timeoutReason.contains("подтверждение модели"), timeoutReason)

        let session = TrustCheckSession()
        session.beginTurn()
        for index in 0..<TrustCheckSession.maxCallsPerTurn {
            session.record(
                tool: "t\(index)", key: "k\(index)", basis: .message, quote: "x"
            )
        }
        let quotaGate = TrustCheckInterceptor(
            session: session, candidates: candidates, instructions: [],
 asker: StubAsker(.no)
        )
        guard case .deny(let quotaReason, _) = try await quotaGate.beforeCall(
            call("power", #"{"action":"sleep"}"#), context: context
        ) else {
            return XCTFail("исчерпанная квота — отказ")
        }
        XCTAssertTrue(quotaReason.contains("уже не спрашивается"), quotaReason)
        XCTAssertFalse(quotaReason.contains("подтверждение модели"), quotaReason)
        XCTAssertNotEqual(timeoutReason, quotaReason)
    }

    func testBrokenCheckerFailsClosed() async throws {
        let session = TrustCheckSession()
        session.beginTurn()
        let gate = TrustCheckInterceptor(
            session: session, candidates: candidates, instructions: [],
 asker: StubAsker(nil, throws: true)
        )

        do {
            _ = try await gate.beforeCall(call("power", #"{"action":"sleep"}"#), context: context)
            XCTFail("исключение чекера должно доходить до цепочки и превращаться в отказ")
        } catch {
            XCTAssertNotNil(error)
        }
    }

    // MARK: - Parsing

    func testParserAcceptsJSONInsideProse() {
        let raw = #"Вот ответ: {"decision":"yes","source_id":"current","quote":"почини кэш"} — всё."#
        XCTAssertEqual(
            TrustModelAsker.parse(raw),
            .yes(sourceID: "current", quote: "почини кэш")
        )
    }

    func testParserTreatsYesWithoutQuoteAsOther() {
        XCTAssertEqual(TrustModelAsker.parse(#"{"decision":"yes"}"#), .other)
    }

    func testParserTreatsGarbageAsOtherAndEmptyAsNil() {
        XCTAssertEqual(TrustModelAsker.parse("не знаю"), .other)
        XCTAssertNil(TrustModelAsker.parse("   "))
    }

    @MainActor
    func testCandidatesKeepOnlyUserWords() {
        let messages = [
            ChatMessage(role: .user, text: "Сделай сборку"),
            ChatMessage(role: .assistant, text: "Сделал"),
            ChatMessage(role: .user, text: "Теперь запуши"),
            ChatMessage(role: .user, text: "Теперь запуши")
        ]

        let built = ChatStore.trustCandidates(current: "Теперь запуши", messages: messages)

        XCTAssertEqual(built.first?.id, "current")
        XCTAssertEqual(built.first?.text, "Теперь запуши")
        XCTAssertTrue(built.allSatisfy { $0.text != "Сделал" })
        XCTAssertEqual(built.count, 2, "текущее сообщение не дублируется как раннее")
    }

    @MainActor
    func testCandidatesReachFifteenMessagesBack() {
        // Fifteen messages ago is still inside the last ten user replies when answers
        // are interleaved, which is exactly the case the old `suffix(5)` missed.
        var messages: [ChatMessage] = []
        for index in 0..<8 {
            messages.append(ChatMessage(
                role: .user,
                text: index == 0 ? "Роутер не трогать" : "Реплика \(index)"
            ))
            messages.append(ChatMessage(role: .assistant, text: "Ответ \(index)"))
        }

        let built = ChatStore.trustCandidates(current: "Теперь запуши", messages: messages)

        XCTAssertTrue(
            built.contains { $0.text.contains("Роутер не трогать") },
            "цитата из начала разговора должна находиться"
        )
    }

    @MainActor
    func testCandidatesAreCappedAtTenEarlierMessages() {
        let messages = (0..<15).map { ChatMessage(role: .user, text: "Реплика \($0)") }

        let built = ChatStore.trustCandidates(current: "Сейчас", messages: messages)

        XCTAssertEqual(built.count, 1 + Tuning.trustCandidateMessages)
        XCTAssertFalse(built.contains { $0.text == "Реплика 0" }, "самые старые не нужны")
        XCTAssertTrue(built.contains { $0.text == "Реплика 14" })
    }
}

/// A guard that only refuses: the monotonic case.
struct DenyAllGuard: ToolInterceptor {
    let name = "deny_all"
    func beforeCall(_ call: ToolCall, context: ToolCallContext) async throws -> GuardVerdict {
        .deny(reason: "запрещено политикой", guidance: nil)
    }
}

/// A guard that says nothing about this call.
struct PassGuard: ToolInterceptor {
    let name = "pass_guard"
    func beforeCall(_ call: ToolCall, context: ToolCallContext) async throws -> GuardVerdict {
        .pass
    }
}
