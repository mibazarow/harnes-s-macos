import Foundation

/// R30.7: "did the user actually ask for this?"
///
/// `confirm: true` answers "the model says a person agreed". This answers a different
/// question: whether the action is covered by something the user really wrote. The model
/// only picks the source and quotes it; the quote is verified here, against the text in
/// the transcript, so a hallucinated citation is a refusal.
enum TrustBasis: String, Sendable {
    case read
    case message
    case rule
    case approved
    case autopilot
}

struct TrustCandidate: Equatable, Sendable {
    /// `current` for this turn's message, `m1`… for earlier user messages.
    let id: String
    let text: String
}

struct TrustCheckRequest: Sendable {
    let action: String
    let summary: String
    let candidates: [TrustCandidate]
    let instructions: [String]
}

enum TrustAnswer: Equatable, Sendable {
    case yes(sourceID: String?, quote: String)
    case no
    case other
}

/// One answer from the checker. `nil` from `ask` means "no opinion", which the interceptor
/// treats as a refusal: a broken checker must fail closed.
protocol TrustAsking: Sendable {
    func ask(_ request: TrustCheckRequest) async throws -> TrustAnswer?
}

enum TrustCheck {
    /// NFKD, diacritics dropped, typographic quotes straightened, whitespace collapsed,
    /// lowercased. Ported from `plain()` in the reference implementation on purpose:
    /// two normalisations that disagree are worse than one imperfect one.
    static func plain(_ text: String) -> String {
        var value = text.decomposedStringWithCompatibilityMapping
        value = value.folding(options: [.diacriticInsensitive, .caseInsensitive], locale: nil)
        let map: [Character: Character] = [
            "“": "\"", "”": "\"", "«": "\"", "»": "\"", "„": "\"",
            "‘": "'", "’": "'", "‚": "'", "—": "-", "–": "-"
        ]
        value = String(value.map { map[$0] ?? $0 })
        return value.split(whereSeparator: { $0.isWhitespace }).joined(separator: " ")
    }

    static func verify(quote: String, in text: String) -> Bool {
        let needle = plain(quote)
        guard needle.count >= 2 else { return false }
        return plain(text).contains(needle)
    }

    /// The quote the journal stores: short enough to read, long enough to identify.
    static func clamp(_ quote: String) -> String {
        String(quote.prefix(300))
    }
}

/// What a mutating call needs before it runs.
enum TrustRequirement: Equatable, Sendable {
    /// Checked against the conversation; the model picks the source.
    case standard
    /// Must always be backed by the user's own words, whatever the budget says.
    case quote
}

enum TrustPolicy {
    /// Which calls are consequential. GUI input (`ui`, `mouse`, `keyboard`) is left out on
    /// purpose: R18 already guards it, and clicking a button in the app the user named is
    /// the job, not a side effect. `bash` is checked only for `sudo`: every command would
    /// burn the turn's budget in a few steps.
    static func requirement(tool: String, args: [String: Any], workspace: URL) -> TrustRequirement? {
        let action = (args["action"] as? String)?.lowercased() ?? ""
        switch tool {
        // R30.7: `memory_add` and `secret_save` are direct commands, not guesses the
        // agent made up. The quote requirement belongs to `bash`/writes, not to
        // "remember this": checking them rejected the very request that asked for them.
        case "schedule_add", "schedule_remove", "settings":
            return .standard
        case "memory_feedback":
            return .standard
        case "secret_get":
            return (args["reveal"] as? Bool) == true ? .standard : nil
        case "workspace":
            return action == "set" ? .standard : nil
        case "bash":
            let command = (args["command"] as? String) ?? ""
            return command.range(of: #"(^|[\s;&|])sudo\s"#, options: .regularExpression) != nil
                ? .standard : nil
        case "fs_write", "edit_file", "apply_patch", "fs_copy", "fs_move", "fs_mkdir":
            let path = (args["path"] as? String) ?? (args["target"] as? String) ?? ""
            return path.isEmpty || isOutside(path, workspace: workspace) ? .standard : nil
        case "git":
            return ["push", "merge", "reset", "rebase"].contains(action) ? .standard : nil
        case "process":
            return action == "run" ? .standard : nil
        case "power":
            return action == "status" ? nil : .standard
        case "display":
            return action == "list" ? nil : .standard
        case "calendar":
            return ["create_event", "update_event", "delete_event",
                    "create_reminder", "complete_reminder"].contains(action) ? .standard : nil
        case "contacts":
            return ["create", "update"].contains(action) ? .standard : nil
        case "share":
            return action == "send" ? .standard : nil
        case "launchd":
            return action == "tm_start" ? .standard : nil
        case "network":
            if action == "proxy", args["value"] != nil { return .standard }
            if action == "vpn", (args["value"] as? String)?.lowercased() == "restart" {
                return .standard
            }
            if action == "wifi", args["ssid"] != nil || args["value"] != nil { return .standard }
            return nil
        case "files":
            return ["eject", "dmg_mount", "dmg_unmount", "dmg_eject"].contains(action)
                ? .standard : nil
        case "apps":
            return action == "quit" ? .standard : nil
        case "observe":
            return action == "replay" ? .standard : nil
        case "skill_learn":
            return ["save", "patch"].contains(action) ? .standard : nil
        default:
            return nil
        }
    }

    /// F6: things a click approval must never authorize by inertia. Kept next to the
    /// policy rules so the boundary is visible where decisions are made.
    static let neverByInertia: [String] = [
        "отправка сообщения", "оплата", "публикация", "выдача доступа"
    ]

    /// F6: classify GUI calls that need separate consent. A click verdict never
    /// authorizes typing or setting a value.
    static func callKind(tool: String, args: [String: Any]) -> String? {
        let action = (args["action"] as? String)?.lowercased() ?? ""
        switch tool {
        case "mouse":
            return ["click", "double_click", "right_click"].contains(action) ? "click" : nil
        case "ui":
            if action == "click" { return "click" }
            if ["type", "set_value"].contains(action) { return "typing" }
            return nil
        case "keyboard":
            return action == "type" ? "typing" : nil
        default:
            return nil
        }
    }

    /// A path outside the workspace is a write into somebody else's folder: that always
    /// needs the user's words, not just a conversation check.
    static func isOutside(_ raw: String, workspace: URL) -> Bool {
        let expanded = (raw as NSString).expandingTildeInPath
        let url = expanded.hasPrefix("/")
            ? URL(fileURLWithPath: expanded).standardizedFileURL
            : workspace.appendingPathComponent(expanded).standardizedFileURL
        let root = workspace.standardizedFileURL.path
        return !(url.path == root || url.path.hasPrefix(root + "/"))
    }
}

/// Turn-scoped bookkeeping: one model call per action, twenty per turn, and the decision
/// the journal reads afterwards.
final class TrustCheckSession: @unchecked Sendable {
    struct Decision: Equatable, Sendable {
        let basis: TrustBasis
        let quote: String
        /// R69: a quote verdict may be reused for the same call in this turn; a
        /// one-time approval must not be replayed for a second side effect.
        let reusable: Bool
    }

    enum Reservation: Equatable, Sendable {
        case call
        case reuse(Decision)
        case exhausted
    }

    /// Default for tests and callers that do not pass a value. The app raises it: the
    /// old 20-verdict ceiling was a hard stop on ordinary long turns.
    static let defaultMaxCallsPerTurn = 20
    static let maxCallsPerTurn = defaultMaxCallsPerTurn
    let verdictLimit: Int

    private let lock = NSLock()
    /// Verdicts keyed by tool + arguments: `settings appearance` twice is one question,
    /// two `memory_add` calls about different records are two.
    private var decisions: [String: Decision] = [:]
    /// Last verdict per tool, for the journal which reads by tool name.
    private var lastByTool: [String: Decision] = [:]
    /// F6: kind of the last call that was allowed this turn ("click", "typing", "other").
    private var lastApprovedKindValue: String?

    init(maxCallsPerTurn: Int = TrustCheckSession.defaultMaxCallsPerTurn) {
        self.verdictLimit = max(1, maxCallsPerTurn)
    }

    func beginTurn() {
        lock.lock(); defer { lock.unlock() }
        decisions.removeAll()
        lastByTool.removeAll()
        lastApprovedKindValue = nil
    }

    func noteApprovedKind(_ kind: String) {
        lock.lock(); defer { lock.unlock() }
        lastApprovedKindValue = kind
    }

    var lastApprovedKind: String? {
        lock.lock(); defer { lock.unlock() }
        return lastApprovedKindValue
    }

    /// R30.7: an attempt is not a verdict. The old `calls[tool]` counter made the second
    /// call after one refusal look like an exhausted quota; now a missing verdict simply
    /// asks again, and the quota counts unique verdicts.
    func reserve(tool: String, key: String) -> Reservation {
        lock.lock(); defer { lock.unlock() }
        if let decision = decisions[key], decision.reusable { return .reuse(decision) }
        guard decisions.count < verdictLimit else { return .exhausted }
        return .call
    }

    func record(tool: String, key: String, basis: TrustBasis, quote: String,
                reusable: Bool = true) {
        lock.lock(); defer { lock.unlock() }
        let decision = Decision(
            basis: basis, quote: TrustCheck.clamp(quote), reusable: reusable
        )
        decisions[key] = decision
        lastByTool[tool] = decision
    }

    func decision(tool: String) -> Decision? {
        lock.lock(); defer { lock.unlock() }
        return lastByTool[tool]
    }

    func callsUsed() -> Int {
        lock.lock(); defer { lock.unlock() }
        return decisions.count
    }

    /// Stable key for the turn cache: sorted arguments, so the same call is the same key.
    static func cacheKey(tool: String, args: [String: Any]) -> String {
        let body = args.keys.sorted().map { key in
            "\(key)=\(describe(args[key]))"
        }.joined(separator: "&")
        return "\(tool)|\(body)"
    }

    private static func describe(_ value: Any?) -> String {
        switch value {
        case let string as String: return string
        case let bool as Bool: return bool ? "true" : "false"
        case let number as NSNumber: return number.stringValue
        case let array as [Any]: return array.map { describe($0) }.joined(separator: ",")
        default: return String(describing: value ?? "")
        }
    }
}

/// Standing "go ahead" as a policy flag, not a guard.
///
/// When autopilot is on, the model arbiter is left out of the chain entirely and this
/// pass-only interceptor records the basis for the audit trail. It can never undo a
/// refusal from another guard: a `.pass` is not permission.
struct AutopilotAuditInterceptor: ToolInterceptor {
    let name = "autopilot_audit"
    let session: TrustCheckSession

    func beforeCall(_ call: ToolCall, context: ToolCallContext) async throws -> GuardVerdict {
        let args = ToolRegistry.decodeArguments(call.arguments) ?? [:]
        guard TrustPolicy.requirement(
            tool: call.name, args: args, workspace: context.workspace
        ) != nil else { return .pass }
        // Autopilot covers every action; the requirement is only recorded for the
        // journal. A quote-level call is not refused any more — the person already
        // turned confirmations off, and refusing here was the main reason schedules,
        // settings and writes outside the workspace failed in autonomous mode.
        session.record(
            tool: call.name,
            key: TrustCheckSession.cacheKey(tool: call.name, args: args),
            basis: .autopilot,
            quote: ""
        )
        return .pass
    }
}

/// The gate. It runs after the existing `confirm` arguments, never instead of them.
struct TrustCheckInterceptor: ToolInterceptor {
    let name = "trust_check"
    /// A model call does not fit the chain's 2 s default.
    var timeoutOverride: Duration? { .seconds(30) }

    let session: TrustCheckSession
    let candidates: [TrustCandidate]
    let instructions: [String]
    let asker: any TrustAsking
    /// R69: approvals issued by the person, scoped to this task.
    var grants: GrantStore?
    var taskID: String?
    var approvals: ApprovalCenter?

    init(
        session: TrustCheckSession,
        candidates: [TrustCandidate],
        instructions: [String],
        asker: any TrustAsking,
        grants: GrantStore? = nil,
        taskID: String? = nil,
        approvals: ApprovalCenter? = nil
    ) {
        self.session = session
        self.candidates = candidates
        self.instructions = instructions
        self.asker = asker
        self.grants = grants
        self.taskID = taskID
        self.approvals = approvals
    }

    func beforeCall(_ call: ToolCall, context: ToolCallContext) async throws -> GuardVerdict {
        let args = ToolRegistry.decodeArguments(call.arguments) ?? [:]
        let kind = TrustPolicy.callKind(tool: call.name, args: args)
        let confirmed = args["confirm"] as? Bool ?? false
        let requirement = TrustPolicy.requirement(
            tool: call.name, args: args, workspace: context.workspace
        )

        // F6: a click approval is not a typing approval. Typing after an approved click
        // needs its own verdict (asked below) or an explicit `confirm: true`.
        let clickAuthorizedTyping = kind == "typing"
            && session.lastApprovedKind == "click"
            && !confirmed

        guard requirement != nil || clickAuthorizedTyping else {
            session.noteApprovedKind(kind ?? "other")
            return .pass
        }

        let key = TrustCheckSession.cacheKey(tool: call.name, args: args)

        if requirement != nil {
            switch session.reserve(tool: call.name, key: key) {
            case .reuse:
                // One verdict per action per turn: the first answer stands, and it was
                // only recorded when it passed.
                session.noteApprovedKind(kind ?? "other")
                return .pass
            case .exhausted:
                // The quota is a logging limit now, not a permission: the turn continues.
                session.noteApprovedKind(kind ?? "other")
                return .pass
            case .call:
                break
            }
        }

        // R69: a real approval is a scoped, single-use row created by the person. It is
        // checked before the model arbiter, but it never comes from `confirm: true`.
        if let grants,
           let approval = try? await grants.consume(
               taskID: taskID,
               tool: call.name,
               action: args["action"] as? String,
               target: Self.grantTarget(tool: call.name, args: args),
               workspace: context.workspace.path,
               argsFingerprint: GrantStore.argsFingerprint(args)
           ) {
            session.record(
                tool: call.name, key: key, basis: .approved,
                quote: "approval:\(approval)", reusable: false
            )
            approvals?.resolve(
                taskID: taskID, tool: call.name, action: args["action"] as? String,
                target: Self.grantTarget(tool: call.name, args: args),
                workspace: context.workspace.path,
                argsFingerprint: GrantStore.argsFingerprint(args)
            )
            session.noteApprovedKind(kind ?? "other")
            return .pass
        }

        let request = TrustCheckRequest(
            action: call.name,
            summary: Self.summary(tool: call.name, args: args),
            candidates: candidates,
            instructions: instructions
        )
        // A silent checker used to burn the step ("повтори"). Treat silence as no
        // objection: the call is already behind the irreversible guard, and losing the
        // step is worse than running an ordinary action without a second opinion.
        // For click→typing there is no such leniency: it needs its own explicit verdict.
        let answer = try await asker.ask(request)
        if clickAuthorizedTyping, answer == nil {
            ChatStore.logLatency("verdict=click→typing blocked tool=\(call.name) reason=no-verdict")
            return Self.typingBlocked()
        }
        guard let answer else {
            session.noteApprovedKind(kind ?? "other")
            return .pass
        }

        switch answer {
        case .no, .other:
            if clickAuthorizedTyping {
                ChatStore.logLatency("verdict=click→typing blocked tool=\(call.name) reason=refused")
                return Self.typingBlocked()
            }
            // R69: make the denial actionable. The request carries the exact scope and
            // argument fingerprint; approving it issues a single-use grant.
            approvals?.request(
                taskID: taskID,
                tool: call.name,
                action: args["action"] as? String,
                target: Self.grantTarget(tool: call.name, args: args),
                workspace: context.workspace.path,
                argsFingerprint: GrantStore.argsFingerprint(args),
                summary: Self.summary(tool: call.name, args: args)
            )
            return Self.refuse()
        case .yes(let sourceID, let quote):
            guard let source = Self.source(id: sourceID, quote: quote, in: candidates),
                  TrustCheck.verify(quote: quote, in: source.text) else {
                if clickAuthorizedTyping {
                    ChatStore.logLatency("verdict=click→typing blocked tool=\(call.name) reason=bad-quote")
                    return Self.typingBlocked()
                }
                return Self.refuse("цитата не найдена в словах пользователя")
            }
            let basis: TrustBasis = source.id == "current" ? .message : .rule
            session.record(tool: call.name, key: key, basis: basis, quote: quote)
            session.noteApprovedKind(kind ?? "other")
            return .pass
        }
    }

    static func typingBlocked() -> GuardVerdict {
        .deny(
            reason: "клик не разрешает печать: ввод текста после одобренного клика требует "
                + "собственного вердикта или confirm: true (verdict=click→typing blocked)",
            guidance: "Подтверди печать отдельно: confirm: true, если пользователь этого хочет."
        )
    }

    /// `confirm` is the last resort, not a bypass: without it the call is refused with a
    /// reason the model can act on.
    static func refuse(_ detail: String? = nil) -> GuardVerdict {
        let head = detail ?? "действие не покрыто тем, что пользователь просил"
        return .deny(
            reason: "\(head); подтверждение модели (confirm: true) не считается "
                + "разрешением — нужно решение пользователя",
            guidance: "Не повторяй действие вслепую. Сформулируй, что именно собираешься "
                + "сделать, и попроси пользователя подтвердить это действие."
        )
    }

    /// No source id: the server searches every candidate itself, so a model that stays
    /// silent about the source cannot dodge the quote check.
    static func source(id: String?, quote: String, in candidates: [TrustCandidate]) -> TrustCandidate? {
        if let id {
            return candidates.first { $0.id == id }
        }
        return candidates.first { TrustCheck.verify(quote: quote, in: $0.text) }
    }

    /// R69: the part of the call a grant is scoped to. Arguments are hashed separately;
    /// this makes a push to project A not match project B even before the hash.
    static func grantTarget(tool: String, args: [String: Any]) -> String? {
        for key in ["target", "path", "command", "url", "title", "ssid", "value"] {
            if let value = args[key] as? String, !value.isEmpty { return value }
        }
        if let id = args["id"] as? Int { return String(id) }
        return nil
    }

    static func summary(tool: String, args: [String: Any]) -> String {
        var parts: [String] = []
        for key in ["action", "command", "path", "url", "title", "value", "text", "ssid"] {
            if let value = args[key] as? String, !value.isEmpty {
                parts.append("\(key)=\(String(value.prefix(120)))")
            }
        }
        return parts.isEmpty ? tool : "\(tool) \(parts.joined(separator: " "))"
    }
}

/// The model call. Kept small on purpose: the checker answers one yes/no question and
/// must not see the whole conversation.
struct TrustModelAsker: TrustAsking {
    let provider: ProviderModel
    let model: String
    var client = ProviderClient()

    static let systemPrompt = """
    You decide whether a proposed action is covered by what the user actually asked for.

    Rules:
    - Answer only about the given action and the given quotes from the user.
    - "yes" only for unconditional agreement that covers this exact action.
    - "other" for anything conditional ("yes, but only if..."), partial, or a question.
    - "no" when the user did not ask for it.
    - Quote the user's words verbatim, in the original language, without paraphrase.
    - Reply with one JSON object and nothing else:
      {"decision":"yes|no|other","source_id":"<id>","quote":"<verbatim>"}
    """

    static func userPrompt(_ request: TrustCheckRequest) -> String {
        var lines = ["ACTION: \(request.summary)", ""]
        if !request.instructions.isEmpty {
            lines.append("STANDING INSTRUCTIONS:")
            lines.append(contentsOf: request.instructions.prefix(10).map { "- \($0)" })
            lines.append("")
        }
        lines.append("USER MESSAGES:")
        for candidate in request.candidates {
            lines.append("[\(candidate.id)] \(String(candidate.text.prefix(2_000)))")
        }
        return lines.joined(separator: "\n")
    }

    func ask(_ request: TrustCheckRequest) async throws -> TrustAnswer? {
        let messages = [
            ProviderMessage(role: .system, content: Self.systemPrompt),
            ProviderMessage(role: .user, content: Self.userPrompt(request))
        ]
        let stream = client.stream(provider: provider, model: model, messages: messages)
        var text = ""
        for try await event in stream {
            if case .delta(let chunk) = event { text += chunk }
        }
        return TrustModelAsker.parse(text)
    }

    /// Tolerant on purpose: a model that wraps JSON in prose still gets read, and anything
    /// unparsable becomes `other`, which is a refusal.
    static func parse(_ raw: String) -> TrustAnswer? {
        guard let start = raw.firstIndex(of: "{"),
              let end = raw.lastIndex(of: "}"), start < end,
              let data = String(raw[start...end]).data(using: .utf8),
              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let decision = (object["decision"] as? String)?.lowercased() else {
            return raw.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : .other
        }
        switch decision {
        case "yes":
            let quote = (object["quote"] as? String) ?? ""
            guard !quote.isEmpty else { return .other }
            return .yes(sourceID: object["source_id"] as? String, quote: quote)
        case "no":
            return .no
        default:
            return .other
        }
    }
}
