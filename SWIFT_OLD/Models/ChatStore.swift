import AppKit
import CryptoKit
import Foundation
import Observation

@MainActor
@Observable
final class ChatStore {
    var messages: [ChatMessage]
    var isStreaming = false
    private(set) var queuedCount = 0
    /// Messages written while a turn is running. Rendered in a dock below the
    /// transcript, never mixed into it: otherwise every new step of the running answer
    /// pushes them up the screen.
    private(set) var queuedMessages: [ChatMessage] = []
    /// R66: a replacement request is started after the cancelled turn fully stops.
    private var replacementMessage: ChatMessage?
    /// R66: durable card for the current task, shown by the UI.
    private(set) var activeTask: TaskCard?
    /// R76: the occurrence this turn is fulfilling, if any.
    private var scheduledOccurrence: ScheduleOccurrence?

    private var streamTask: Task<Void, Never>?
    var commandTask: Task<Void, Never>?
    /// R78: one serial writer. Delayed writes cannot reorder the transcript because the
    /// next write waits for the previous one, not for a detached task to happen to run
    /// first.
    private var writeTail: Task<Void, Never>?
    /// Logical order assigned on the main actor before the row exists, so UI order and
    /// storage order are the same fact.
    private var nextSequence: Int64 = 1
    private var runID = UUID().uuidString
    private var lastCheckpointAt: Date?
    /// R56: a failed journal write is degradation worth saying once per turn, not a
    /// silent success.
    private var journalWriteNoticed = false
    /// R39: when each running tool call started, keyed by trace id. Used once to fill
    /// `ToolTrace.duration` when the call finishes; nothing is persisted from here.
    private var toolStartedAt: [UUID: Date] = [:]

    /// Text that arrived from the provider but is not painted yet. See `scheduleFlush`.
    var pendingText = ""
    var pendingID = UUID()
    /// Reasoning follows the same buffer. Appending it straight into `messages` on
    /// every chunk republished the whole transcript per token and starved the main
    /// thread during streaming (the UI section of the task file).
    var pendingReasoning = ""
    var pendingReasoningID = UUID()
    var flushTask: Task<Void, Never>?
    /// R40: arrival of the first chunk of the current bubble. Cleared once it is
    /// painted; the difference goes to `latency.log`.
    @ObservationIgnored var firstChunkAt: ContinuousClock.Instant?

    private var replyIndex = 0
    let services: AppServices?
    private let commands: SlashCommandRouter?
    let composer = ContextComposer()
    private let client = ProviderClient()
    var checkpointSummary: String = ""
    private var planMode = false
    var checkpointCovered: Int = 0
    /// Last message already folded into the checkpoint: everything up to it is replaced
    /// by the summary and must not be sent again.
    var compactedThroughID: UUID?
    /// Window of the model used on the previous turn. A drop means the history that fit
    /// a minute ago no longer fits, and the request must be compacted before sending.
    var lastContextWindow: Int?
    private var registry: ToolRegistry?
    private var memoryTouchedThisTurn = false
    /// R30.8: the memory block is read once per turn and shared by the prompt and the
    /// trust instructions. Nil means "outside a turn" — the prompt then reads its own.
    private var promptMemoryBlock: [MemoryItem]?
    /// R46: the question-specific tail of the memory block. Kept separately so the
    /// stable part stays byte-identical and only the tail changes between turns.
    private var promptMemoryQueryBlock: [MemoryItem]?
    var compactionTask: Task<Void, Never>?
    /// Compaction is expensive and can fail for reasons outside our control (provider
    /// down, summary rejected). Without a cooldown a broken summary would be retried on
    /// every single turn, doubling the cost of a conversation that is already in trouble.
    var compactionFailures = 0
    var compactionCooldownUntil: Date?
    /// Calibration of the local token estimate against provider-reported usage.
    let calibration: TokenCalibration
    /// Scale applied to every "does it fit" decision, refreshed from `calibration`.
    var estimateScale: Double = 1
    /// What the composer shows about the context window. Snapshotted once per request
    /// instead of recomputed in the view: `RootView` used to read `messages` through the
    /// context plan, and every 60 ms paint tick re-evaluated the composer — and the stop
    /// button's animation with it.
    var contextUsage: ContextUsage?
    /// D10: what the provider actually billed for the last prompt. Unlike
    /// `contextUsage`, this is not rebuilt from a request plan, so the status line keeps
    /// a real number after the turn ends instead of dying with the measurement.
    private(set) var lastMeasuredPrompt: Int?
    private(set) var lastPromptWindow: Int?
    /// The bubble that just settled. Its text is typed out by the UI; history and older
    /// bubbles are rendered immediately. `isStreaming` alone is not a signal — the final
    /// answer settles in the same runloop turn that clears it.
    var revealID: UUID?
    /// R33: ⌘F search over the visible transcript.
    let search = TranscriptSearch()
    /// R34: ⌘K command palette.
    let palette = CommandPaletteState()
    /// Serialized tool catalog price for the current run, counted against the window.
    var schemaTokens: Int = 0
    /// M39: fingerprint of the system prompt plus the tool catalog for the request in
    /// flight. Logged next to `prompt_tokens` so a cold prefix is visible as a change,
    /// not guessed from a low cache ratio.
    var prefixHash: String = "-"
    /// Session-scoped catalog expansions, shared across turns.
    let toolCatalog = ToolCatalogState()
    /// Background processes survive turns; the registry is rebuilt per turn, this is not.
    let backgroundProcesses = BackgroundProcessService()
    /// R18.11: per-turn GUI budget, abort flag and focus bookkeeping. The ceilings are
    /// deliberately high: the old 40/300/20 numbers stopped ordinary multi-step work.
    let guiSession = GUIControlSession(limits: GUIControlLimits(
        maxClicks: 400, maxEvents: 4_000, maxClicksWithoutProgress: 200
    ))
    /// R30.7: one trust check per action per turn. The quota is a log budget, not a
    /// permission limit; 500 keeps a long autonomous turn from running out.
    let trustSession = TrustCheckSession(maxCallsPerTurn: 500)
    /// Stable per app run; passed to every request so the provider keeps one cache slot
    /// warm instead of shuffling requests between slots.
    var promptCacheKey = UUID().uuidString
    /// Workspace the current cache key belongs to; a switch rotates the key because the
    /// system prompt and every relative path changed under the same prefix.
    private var lastWorkspace: URL?
    /// First message of the task in progress. Everything before it belongs to closed
    /// tasks and may be pruned from the request.
    var taskStartIndex: Int = 0
    /// Set when a compaction ran in this window: pruning rides along with it so the
    /// cached prefix is reset once, not twice.
    var compactedInWindow = false
    /// A task just closed: prune its finished outputs on the next request.
    var pruneAtBoundary = false
    private var oldestStoredID: Int64?
    private(set) var hasMoreHistory = false
    private(set) var isLoadingOlder = false
    /// Threshold used for compaction and for the outgoing window. Set from settings.
    var compactionThreshold: Double = 80
    /// Where the two working-model choices live. Shared with the settings tab, so a
    /// pick there applies to the next turn without restarting.
    var modelDefaults: UserDefaults = .standard
    /// Last assembled system prompt, reused for the footer budget so the numbers match.
    var cachedSystemPrompt = Prompts.system
    /// Last `contextPlan` result, keyed by everything that plan depends on.
    var planCache: (signature: String, plan: ContextPlan)?

    init(services: AppServices? = nil) {
        self.services = services
        self.calibration = TokenCalibration(database: services?.database)
        self.commands = services.map {
            SlashCommandRouter(
                skills: $0.skills,
                mcp: $0.mcp,
                secrets: $0.secrets,
                memory: $0.memory,
                embeddings: $0.embeddings,
                workspace: $0.workspaceState
            )
        }
        #if DEBUG
        if let demo = DemoTranscript.messages {
            self.messages = demo
            return
        }
        #endif

        self.messages = [
            ChatMessage(
                role: .assistant,
                text: """
                # HARNES-S

                Готов к работе. Подключи провайдера в настройках (⌘,) — и пиши.

                ```bash
                $ harness --status
                workspace  ~/HARNES_S_DATA/workspace
                memory     локальная SQLite
                provider   настраивается
                ```

                Можно кидать файлы прямо в поле ввода: картинки показываются превьюшкой и уходят в модель, текст читается как контекст.
                """
            )
        ]
    }

    /// R76: actions carry their original workspace and finish the occurrence by result.
    func sendScheduled(_ occurrence: ScheduleOccurrence) {
        scheduledOccurrence = occurrence
        if let workspace = occurrence.workspace {
            let url = URL(fileURLWithPath: workspace)
            services?.workspaceState.url = url
            WorkspaceBookmarks.setCurrent(url)
        }
        send(occurrence.prompt)
    }

    func send(_ text: String, attachments: [ChatAttachment] = []) {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty || !attachments.isEmpty else { return }

        memoryTouchedThisTurn = false

        if let services {
            Task { await services.style.observe(trimmed) }
        }

        if isStreaming {
            if Self.isReplacement(trimmed) {
                // R66: "stop, do B instead" replaces the goal before another mutation.
                // The old turn is cancelled, the queued old requests are dropped, and B
                // starts only after cancellation settles.
                let replacement = ChatMessage(
                    role: .user, text: trimmed, attachments: attachments, state: .queued
                )
                queuedMessages.removeAll()
                queuedCount = 0
                replacementMessage = replacement
                persistUser(replacement, status: "queued")
                stop()
                return
            }
            let queued = ChatMessage(
                role: .user, text: trimmed, attachments: attachments, state: .queued
            )
            queuedMessages.append(queued)
            queuedCount = queuedMessages.count
            // R66: queued text survives a crash; it is not "in flight".
            persistUser(queued, status: "queued")
            return
        }

        // A plan belongs to the turn that produced it. Keeping it forever left a stale
        // checklist hanging under the transcript after the task was long done.
        services?.todos.clearIfFinished()

        retryUnsavedMessages()
        let userMessage = ChatMessage(role: .user, text: trimmed, attachments: attachments)
        messages.append(userMessage)
        persistUser(userMessage)
        start(trimmed, attachments: attachments)
    }

    private func start(_ text: String, attachments: [ChatAttachment]) {
        runID = UUID().uuidString
        journalWriteNoticed = false
        // R42: only a known command name in the first token runs a command. A path
        // like `/Users/mb/...` is ordinary text and goes to the model.
        if attachments.isEmpty, CommandCatalog.isCommand(text) {
            runCommand(text)
            return
        }

        announceEnvironmentIfNeeded()

        let assistantID = appendAssistant()
        activeAnswerLength = effectiveAnswerLength(for: text)

        isStreaming = true
        streamTask = Task { [weak self] in
            guard let self else { return }
            if let services = self.services {
                let continuation = Self.isContinuation(text)
                let goal = continuation ? (self.activeTask?.goal ?? text) : text
                self.activeTask = try? await services.tasks.begin(
                    goal: goal, workspace: services.workspaceState.url.path,
                    constraints: self.promptMemoryBlock?.filter {
                        $0.area == "preferences" || $0.area == "lessons"
                    }.map(\.content) ?? [],
                    criteria: Self.initialCriteria(for: text),
                    runID: self.runID, continuation: continuation
                )
            }
            await self.runTurn(text: text, attachments: attachments, assistantID: assistantID)
        }
    }

    func appendAssistant() -> UUID {
        let message = ChatMessage(role: .assistant, text: "", state: .streaming)
        messages.append(message)
        // A fresh bubble starts its own paint measurement (R40).
        firstChunkAt = nil
        return messages[messages.count - 1].id
    }

    /// R35: on the first turn of a fresh chat, say once what this machine is missing.
    /// A separate system line, not part of the answer: it must never be sent to the
    /// model as if the assistant had said it, and it must not repeat on every launch.
    private func announceEnvironmentIfNeeded() {
        guard !messages.contains(where: { $0.role == .user }) else { return }
        let lines = EnvironmentNoticeStore().takeNotices(current: EnvironmentCheck.state())
        guard !lines.isEmpty else { return }
        notice(lines.joined(separator: "\n\n"))
    }

    private func runTurn(text: String, attachments: [ChatAttachment], assistantID initialID: UUID) async {
        // Each model request gets its own bubble. One long run otherwise piles new
        // reasoning on top of an answer the user has already read.
        var assistantID = initialID
        var stepIndex = 0
        // The memory snapshot belongs to this turn; the next one reads fresh records.
        defer {
            promptMemoryBlock = nil
            promptMemoryQueryBlock = nil
        }

        // R18.11: a fresh stop flag and a fresh click/event budget for this turn. The
        // focus restore runs on every exit path, including errors and Stop.
        let workspace = AppPaths.workspaceDirectory
        if let lastWorkspace, lastWorkspace != workspace {
            promptCacheKey = UUID().uuidString
            Self.logLatency("workspace_switch to=\(workspace.path) cache_key=rotated")
        }
        lastWorkspace = workspace
        guiSession.beginTurn(
            originalFrontmost: NSWorkspace.shared.frontmostApplication?.processIdentifier
        )
        AgentAbortSignal.shared.clear()
        defer {
            let current = NSWorkspace.shared.frontmostApplication?.processIdentifier
            if let pid = guiSession.restoreTarget(current: current) {
                NSRunningApplication(processIdentifier: pid)?.activate()
                Self.logLatency("focus_restored pid=\(pid)")
            }
        }

        // The plan outlives a turn while steps are open; mark it so the model knows the
        // checklist is a continuation, not something it wrote in this turn.
        services?.todos.beginTurn()
        // A skill restriction lives for the turn that read it.
        await services?.skillScope.clear()

        guard let services else {
            if recoveryMode {
                finish(assistantID, notice: "База данных не открыта. Отправка отключена: "
                    + "открой восстановление данных в настройках.")
            } else {
                await mockReply(for: text, assistantID: assistantID)
            }
            return
        }

        switch await services.usage.checkBudget() {
        case .denied(let reason):
            finish(assistantID, notice: "Ход не начат: " + reason)
            return
        case .unknownTariff(let callsLeft):
            if let callsLeft {
                notice("Тариф провайдеру не задан: денежный потолок не гарантируется, "
                    + "действует лимит вызовов, осталось \(callsLeft).")
            } else {
                notice("Тариф провайдеру не задан: стоимость запросов считается неизвестной.")
            }
        case .allowed:
            break
        }

        let provider: ProviderModel?
        do {
            provider = try await activeProvider(services)
        } catch {
            finish(assistantID, notice: "Не удалось прочитать провайдеров: \(error.localizedDescription)")
            return
        }

        guard let provider else {
            await mockReply(for: text, assistantID: assistantID)
            return
        }

        // R59: retry failed extractions from the original messages before the new turn.
        // Missing sources are abandoned; the queue is bounded.
        _ = await ExtractionRetry.run(
            services: services, provider: provider,
            model: provider.defaultModel ?? provider.models.first ?? ""
        )

        let model = (try? await resolvedMain(services))?.model
            ?? provider.defaultModel ?? provider.models.first ?? ""
        guard !model.isEmpty else {
            finish(assistantID, notice: "Не выбрана модель. Открой настройки → Провайдеры → Основная модель.")
            return
        }

        // R79: check vision before a paid request. Silently dropping the image would be
        // a different lie.
        let images = attachments.filter { $0.kind == .image }
        if !images.isEmpty, !provider.supportsVision(model: model) {
            finish(assistantID, notice: "Модель \(model) не заявлена как vision. "
                + "Убери изображения или выбери другую модель; запрос не отправлен.")
            return
        }

        // R30.7: the checker sees the user's own words only — this turn's message and
        // the last ten earlier ones. Standing preferences from memory are the only
        // extra source. R30.8: one memory read serves both the prompt and this list.
        trustSession.beginTurn()
        let trustCandidates = Self.trustCandidates(current: text, messages: messages)
        let memorySelection = await Self.promptMemoriesWithOverflow(
            services: services, query: text, messages: messages,
            allowLocalOnly: provider.isLocalEndpoint
        )
        promptMemoryBlock = memorySelection.items
        promptMemoryQueryBlock = memorySelection.queryItems
        promptMemoryOmitted = memorySelection.omitted
        promptMemoryOmittedByArea = memorySelection.omittedByArea
        let receipt = MemoryReceipt(
            included: memorySelection.items.map(\.id),
            queryIncluded: memorySelection.queryItems.map(\.id),
            omitted: memorySelection.omitted,
            mode: memorySelection.mode,
            reason: memorySelection.reason,
            incomplete: memorySelection.incomplete
        )
        if let index = messages.firstIndex(where: { $0.id == assistantID }) {
            messages[index].memoryReceipt = receipt
        }
        let trustInstructions = (promptMemoryBlock ?? [])
            .filter { $0.area == "preferences" || $0.area == "lessons" }
            .map(\.content)

        // R32.3: one counter per turn. The line is written on every exit path, so a
        // turn that never asked the memory is visible too.
        let memoryUsage = MemoryUsageCounter()
        defer {
            let counts = memoryUsage.snapshot
            Self.logLatency(MemoryUsageCounter.logLine(calls: counts.calls, hits: counts.hits))
        }

        let registry = makeRegistry(
            text: text,
            provider: provider,
            model: model,
            services: services,
            trustCandidates: trustCandidates,
            trustInstructions: trustInstructions,
            memoryUsage: memoryUsage
        )

        schemaTokens = await registry.schemaTokenCost()
        let prepStart = ContinuousClock.now
        var history = await buildHistory(
            text: text,
            attachments: attachments,
            contextWindow: window(for: provider, model: model).window,
            provider: provider,
            model: model,
            services: services
        )
        let prepMs = Elapsed.millis(since: prepStart)
        let promptChars = history.reduce(0) { $0 + $1.content.count }
        // The system prompt is final only after `buildHistory` has had its chance to
        // compact and rebuild it; hashing earlier would describe a request that was
        // never sent.
        let schemas = await registry.schemas()
        prefixHash = PromptPrefix.hash(system: history.first?.content ?? "", tools: schemas)
        Self.logLatency(
            "prep_ms=\(prepMs) prompt_chars=\(promptChars) messages=\(history.count) "
            + "model=\(model) prefix_hash=\(prefixHash)"
        )
        let calibration = self.calibration
        var loop = AgentLoop(
            provider: provider,
            model: model,
            registry: registry,
            cacheKey: promptCacheKey
        )
        // No step ceiling in the app: LoopGuard still stops a real loop, but a long
        // multi-file task must not die on an arbitrary fuse.
        loop.maxSteps = nil
        let envelope = prefixHash
        let statusWindow = window(for: provider, model: model).window
        loop.onEnvelope = { [services] estimated, limit in
            services.envelopes.update(estimated: estimated, limit: limit, model: model)
        }
        loop.onUsage = { measured, estimated in
            await calibration.record(
                providerID: provider.id, model: model, measured: measured,
                estimated: estimated, envelopeHash: envelope
            )
            await MainActor.run {
                self.recordMeasuredPrompt(measured, window: statusWindow)
            }
            // R31.4: the estimate is what the window and the compaction trigger are
            // built from, so a silent drift is a budget bug nobody sees. One line per
            // request, with the twenty-request average next to it.
            let drift = await calibration.drift(
                providerID: provider.id, model: model, envelopeHash: envelope
            )
            // D7: say whether this request's ratio is usable for scaling or only an
            // estimate: a mismatched envelope never becomes a factor.
            let basis = await calibration.scale(
                providerID: provider.id, model: model, envelopeHash: envelope
            ) == 1 ? "estimated" : "usage"
            Self.logLatency(TokenCalibration.logLine(
                measured: measured, estimated: estimated, drift: drift, basis: basis
            ))
        }

        var corrected = false
        var overflowStep = 0

        turn: while true {
        do {
            while true {
                var toolCallsInTurn = 0

                var firstTokenLogged = false
                let requestStart = ContinuousClock.now
                var repetitionStopped = false
                var truncatedReason: String?
                var lastLoopCheck = 0
                var lastReasoningCheck = 0
                stream: for try await event in loop.run(history: history) {
                    if Task.isCancelled { break }
                    if !firstTokenLogged {
                        firstTokenLogged = true
                        Self.logLatency("first_token=\(Elapsed.millis(since: requestStart))ms")
                    }
                    switch event {
                    case .stepStarted:
                        if stepIndex > 0 {
                            settle(assistantID)
                            assistantID = appendAssistant()
                        }
                        stepIndex += 1
                    case .delta(let chunk):
                        append(chunk, to: assistantID)
                        // A degenerate generation repeats itself in the text, not in
                        // the tool calls, so LoopGuard cannot see it. Checking the tail
                        // every few hundred characters is enough to catch it early
                        // without measuring on every token.
                        let soFar = messageText(of: assistantID)
                        let length = soFar.utf8.count
                        if length - lastLoopCheck >= Tuning.repetitionCheckStep {
                            lastLoopCheck = length
                            if RepetitionGuard.isLooping(String(soFar.suffix(Tuning.repetitionTail))) {
                                repetitionStopped = true
                                // The pending tail is part of what looped, so it must
                                // reach the bubble before trimming.
                                break stream
                            }
                        }
                    case .reasoning(let chunk):
                        appendReasoning(chunk, to: assistantID)
                        // Reasoning can loop too, and it burns tokens before the first
                        // visible character ever appears. Same check, different buffer.
                        let reasoningLength = reasoningText(of: assistantID).utf8.count
                        if reasoningLength - lastReasoningCheck >= 400 {
                            lastReasoningCheck = reasoningLength
                            if RepetitionGuard.isLooping(reasoningText(of: assistantID)) {
                                repetitionStopped = true
                                break stream
                            }
                        }
                    case .toolStarted(let name, let summary):
                        toolCallsInTurn += 1
                        addTool(name: name, summary: summary, running: true, to: assistantID)
                    case .toolFinished(let callID, let name, let arguments, let summary, let output, let isError, let imagePath):
                        finishTool(
                            callID: callID, name: name, arguments: arguments,
                            summary: summary, originalLength: output.count,
                            isError: isError, imagePath: imagePath, in: assistantID
                        )
                        await recordExchange(
                            callID: callID,
                            name: name,
                            arguments: arguments,
                            output: output,
                            isError: isError,
                            in: assistantID
                        )
                        // R30.6: one row per step, reads included. The quote is the
                        // user's own request — trust check (R30.7) is not enabled yet.
                        do { _ = try await services.actions.record(ActionJournal.Draft(
                            sessionID: promptCacheKey,
                            messageID: assistantID.uuidString,
                            step: stepIndex,
                            tool: name,
                            args: arguments,
                            outcome: isError ? "failed" : "done",
                            model: model,
                            promptTokens: 0, completionTokens: 0, costUSD: 0,
                            becauseKind: trustSession.decision(tool: name)?.basis.rawValue
                                ?? (autopilot ? "autopilot" : "message"),
                            // Autopilot records an empty quote: there was no question to
                            // the checker, so the turn's message is the honest citation.
                            becauseQuote: trustSession.decision(tool: name)
                                .flatMap { $0.quote.isEmpty ? nil : $0.quote } ?? text,
                            // B8: a failed call without its reason cannot be diagnosed.
                            error: isError ? output : nil
                        )) } catch {
                            if !journalWriteNoticed {
                                journalWriteNoticed = true
                                notice("Журнал действий не записался: \(error.localizedDescription)")
                            }
                        }
                    case .usage(let promptTokens, let completionTokens, let cacheHit, let cacheMiss):
                        let ratio = promptTokens > 0 ? cacheHit * 100 / promptTokens : 0
                        Self.logLatency(
                            "cache_hit=\(cacheHit) cache_miss=\(cacheMiss) "
                            + "prompt_tokens=\(promptTokens) completion_tokens=\(completionTokens) "
                            + "cache_ratio=\(ratio)% prefix_hash=\(prefixHash)"
                        )
                        estimateScale = await calibration.scale(providerID: provider.id, model: model, envelopeHash: prefixHash)
                        do {
                            let cost = UsageService.cost(
                                promptTokens: promptTokens,
                                completionTokens: completionTokens,
                                inputPrice: provider.inputPrice,
                                outputPrice: provider.outputPrice
                            )
                            let totals = await services.usage.add(
                                promptTokens: promptTokens,
                                completionTokens: completionTokens,
                                cachedTokens: cacheHit,
                                cost: cost,
                                basis: UsageService.basis(
                                    inputPrice: provider.inputPrice,
                                    outputPrice: provider.outputPrice
                                )
                            )
                            if let error = await services.usage.persistenceError() {
                                notice("Учёт стоимости не сохранился: " + error)
                            }
                            spent = totals.cost
                            // R30.6: the model call itself, with its own cost. A local
                            // model has cost 0 and the journal says so instead of "—".
                            do { _ = try await services.actions.record(ActionJournal.Draft(
                                sessionID: promptCacheKey,
                                messageID: assistantID.uuidString,
                                step: stepIndex,
                                tool: "model",
                                args: "",
                                outcome: "done",
                                model: model,
                                promptTokens: promptTokens,
                                completionTokens: completionTokens,
                                costUSD: cost ?? 0,
                                becauseKind: autopilot ? "autopilot" : "message",
                                becauseQuote: text,
                                // B10: this row is a model call, not a tool call.
                                kind: "model"
                            )) } catch {
                                if !journalWriteNoticed {
                                    journalWriteNoticed = true
                                    notice("Журнал действий не записался: "
                                        + error.localizedDescription)
                                }
                            }
                        }
                    case .truncated(let reason):
                        truncatedReason = reason
                    case .completed:
                        break
                    }
                }

                if Task.isCancelled { break }

                if repetitionStopped {
                    trimLoop(assistantID)
                    markLoopWarning(assistantID)
                    break
                }

                if let truncatedReason {
                    markTruncationWarning(assistantID, reason: truncatedReason)
                    break
                }

                let answer = messages.first(where: { $0.id == assistantID })?.text ?? ""

                // "Did not even try": refuse without a single tool call.
                // One corrective turn, never a loop.
                if !corrected,
                   NoAttemptGuard.shouldCorrect(
                       request: text,
                       toolCallsMadeInRun: toolCallsInTurn,
                       finalText: answer
                   ) {
                    corrected = true
                    history.append(ProviderMessage(role: .system, content: NoAttemptGuard.correctiveMessage))
                    // Internal bookkeeping belongs in the log, not in the transcript:
                    // a second bubble and a service note read as two answers.
                    Self.logLatency("no_attempt_guard fired")
                    continue
                }

                break
            }

            guard !Task.isCancelled else { return }
            let finalStepHadTools = messages.first(where: { $0.id == assistantID })?
                .exchanges.isEmpty == false
            finish(assistantID)
            if !finalStepHadTools {
                recordTaskBoundary(services: services)
            }
            applyFalseSuccessGuard(userText: text, assistantID: assistantID)
            // Compaction is bookkeeping, not part of answering: run it after the
            // answer so it never adds a second model round-trip before the first token.
            scheduleCompaction(provider: provider, model: model, services: services)
            await maybeExtractStyleCard(provider: provider, model: model, services: services)
            return
        } catch {
            guard !Task.isCancelled else { return }
            // The provider rejected the request as too long. Retrying the same body is
            // pointless, so compact harder and try once more: this is the one case where
            // the estimate was provably low and only the provider knew the real limit.
            if overflowStep < Self.overflowShrinkSteps.count,
               let providerError = error as? ProviderError,
               providerError.isContextOverflow,
               await compactAfterOverflow(
                   provider: provider,
                   model: model,
                   services: services,
                   fraction: Self.overflowShrinkSteps[overflowStep]
               ) {
                let fraction = Self.overflowShrinkSteps[overflowStep]
                overflowStep += 1
                settle(assistantID)
                assistantID = appendAssistant()
                stepIndex = 0
                notice("Провайдер отклонил запрос по длине контекста. Сжал до \(Int(fraction * 100))% бюджета и повторяю.")
                history = await buildHistory(
                    text: text,
                    attachments: attachments,
                    contextWindow: window(for: provider, model: model).window,
                    provider: provider,
                    model: model,
                    services: services
                )
                continue turn
            }

            finish(assistantID, notice: "Ошибка: \(error.localizedDescription)")
            return
        }
        }
    }

    /// R34.2: the window actually used for budgets. A known model name wins over the
    /// stored number unless the person set the number explicitly.
    func window(
        for provider: ProviderModel,
        model: String
    ) -> ContextWindowResolution {
        ModelContextPreferences.resolve(
            providerID: provider.id, model: model, providerWindow: provider.contextWindow
        )
    }

    /// R34.1: records that did not fit the memory budget this turn.
    var promptMemoryOmitted = 0
    /// B9: how many records and tokens the memory block actually put into the prompt.
    /// Set where the block is assembled, so the number describes the request that was
    /// sent, not the records that existed.
    var promptMemoryCount = 0
    var promptMemoryTokens = 0
    /// B6: how many records the budget dropped, per area. Without this the block looks
    /// complete while half of it never reaches the model.
    var promptMemoryOmittedByArea: [String: Int] = [:]
    /// R30.8: the prompt block, read once per turn.
    ///
    /// The block deliberately ignores the current question. Ordering it by relevance to
    /// the latest message looked helpful and cost the provider cache on every turn: the
    /// memory block sits inside the system prefix, so a new order invalidated every
    /// block after it even when nothing had been remembered or forgotten (M37). Query
    /// relevance still drives `memory_search`; the prompt keeps a stable order.
    static func promptMemories(services: AppServices, query _: String) async -> [MemoryItem] {
        // M37: the stable block ignores the question on purpose. The query-specific
        // records live in a separate tail (`queryItems`), so this list stays identical
        // between two turns that ask different things.
        await promptMemoriesWithOverflow(
            services: services, query: "", messages: []
        ).items
    }

    static func promptMemoriesWithOverflow(
        services: AppServices,
        query: String,
        messages: [ChatMessage],
        allowLocalOnly: Bool = false
    ) async -> (
        items: [MemoryItem],
        omitted: Int,
        omittedByArea: [String: Int],
        queryItems: [MemoryItem],
        mode: String,
        reason: String,
        incomplete: Bool
    ) {
        var visibility = MemoryVisibility.current(
            projectRoot: services.workspaceState.url.path
        )
        visibility.allowLocalOnly = allowLocalOnly
        let hybrid = HybridSearch(
            memory: services.memory, embeddings: services.embeddings,
            visibility: visibility
        )
        let overflow = try? await services.memory.forPromptWithOverflow(
            query: Self.expandedQuery(query, messages: messages),
            visibility: visibility,
            retrieve: { query, limit in
                await hybrid.retrieve(query, limit: limit)
            }
        )
        return (
            overflow?.items ?? [], overflow?.omitted ?? 0,
            overflow?.omittedByArea ?? [:], overflow?.queryItems ?? [],
            overflow?.retrieval?.mode.rawValue ?? "unknown",
            overflow?.retrieval?.reason ?? "память не запрашивалась",
            overflow?.retrieval?.incomplete ?? false
        )
    }

    /// R58: a follow-up like "а тот сервер?" carries meaning only with the last turn.
    /// The expansion is bounded; it is not the whole dialogue.
    static func expandedQuery(_ query: String, messages: [ChatMessage]) -> String {
        guard query.count < 80 else { return query }
        let recent = messages.suffix(3)
            .filter { $0.role == .user && $0.state == .complete }
            .map { String($0.text.prefix(120)) }
            .joined(separator: " ")
        guard !recent.isEmpty else { return query }
        return query + " " + recent
    }

    /// R30.7: `current` is this turn's message; earlier user messages are the fallback
    /// sources. Assistant text, tool results and file content never become candidates.
    static func trustCandidates(current: String, messages: [ChatMessage]) -> [TrustCandidate] {
        var result = [TrustCandidate(id: "current", text: String(current.prefix(4_000)))]
        let earlier = messages
            .filter { $0.role == .user && $0.text != current }
            .suffix(Tuning.trustCandidateMessages)
            .reversed()
        for (index, message) in earlier.enumerated() {
            result.append(TrustCandidate(
                id: "m\(index + 1)", text: String(message.text.prefix(2_000))
            ))
        }
        return result
    }

    /// Runs the tone-card pass only when it is due: enough samples, not neutral,
    /// and outside the cooldown. Failures are silent by design.
    private func maybeExtractStyleCard(
        provider: ProviderModel,
        model: String,
        services: AppServices
    ) async {
        if case .denied(let reason) = await services.usage.checkBudget() {
            Self.logLatency("style extraction skipped: " + reason)
            return
        }
        guard await services.style.shouldExtractCard() else { return }

        let recent = messages
            .filter { $0.role == .user }
            .suffix(30)
            .map(\.text)

        guard let sample = StyleCardExtractor.transcript(from: Array(recent)) else { return }

        let extractor = StyleCardExtractor()
        guard let card = await extractor.extract(
            transcript: sample.text,
            provider: provider,
            model: provider.cheapModel ?? model,
            usage: services.usage
        ) else { return }

        await services.style.setCard(card)
    }

    /// Adds an honesty note when the model claims success without confirming evidence.
    /// Mecha appends a note rather than silently trusting the claim; so do we.
    private func applyFalseSuccessGuard(userText: String, assistantID: UUID) {
        guard let index = messages.firstIndex(where: { $0.id == assistantID }) else { return }
        let answer = messages[index].text
        guard !answer.isEmpty else { return }

        let lastErrored = messages[index].tools.last?.isError ?? false
        let toolCalls = messages[index].tools.count

        var warnings: [String] = messages[index].warning.map { [$0] } ?? []

        if let note = FalseSuccessGuard.note(
            userText: userText,
            assistantText: answer,
            toolCallsInTurn: toolCalls,
            lastToolErrored: lastErrored
        ) {
            warnings.append(note)
        }

        if let note = CapabilityClaimGuard.note(for: answer) {
            warnings.append(note + ".")
        }

        // A separate field, not appended text: the model must not read this back as
        // its own previous answer on the next turn.
        messages[index].warning = warnings.isEmpty ? nil : warnings.joined(separator: " ")
    }

    func activeProvider(_ services: AppServices) async throws -> ProviderModel? {
        try await resolvedMain(services)?.provider
    }

    /// The provider and model the next turn will use: the app-wide choice from the
    /// Providers tab, else the first provider's default model.
    func resolvedMain(_ services: AppServices) async throws -> (provider: ProviderModel, model: String)? {
        let providers = try await services.providers.list()
        return ModelSelection.resolveOrDefault(
            modelDefaults.string(forKey: ModelSelection.mainModelKey) ?? "",
            in: providers
        )
    }

    func buildSystemPrompt(services: AppServices?) async -> String {
        var parts: [String] = [Prompts.system]

        // Project rules go right after the base prompt: they are the most specific
        // instructions in the request and every reference agent loads them.
        let projectInstructions = await ProjectInstructions.shared.load(workspace: AppPaths.workspaceDirectory)
        if !projectInstructions.isEmpty {
            let body = projectInstructions.map { item in
                "## \(item.path)\n\(item.text)"
            }.joined(separator: "\n\n")
            // R34.1: a long AGENTS.md chain must not push the conversation out.
            let clipped = PromptBlockBudget.clip(
                body, limit: PromptBlockBudget.projectInstructionsChars
            )
            var block = """

            # Project instructions
            These files come from the project itself. Follow them for this workspace; they
            never override the safety rules above. A nested file refines a root one.
            \(clipped.text)
            """
            if clipped.omitted > 0 {
                block += "\n" + PromptBlockBudget.omittedLine(clipped.omitted)
            }
            parts.append(block)
        }

        if let services {
            let skillIndex = await services.skills.promptIndex(
                query: messages.last(where: { $0.role == .user })?.text
            )
            if !skillIndex.isEmpty {
                let clipped = PromptBlockBudget.clip(
                    skillIndex, limit: PromptBlockBudget.skillsChars
                )
                var block = """

                # Skills
                Installed skills are reusable instruction sets written for specific tasks. When a request matches a skill, call `skill_read` with its name and follow the loaded instructions. Skills are guidance, not permission: the workspace, safety and confirmation rules above still apply.
                \(clipped.text)
                """
                if clipped.omitted > 0 {
                    block += "\n" + PromptBlockBudget.omittedLine(clipped.omitted)
                }
                parts.append(block)
            }
        }

        let memories: [MemoryItem]
        if let promptMemoryBlock {
            memories = promptMemoryBlock
        } else if let services {
            let visibility = MemoryVisibility.current(
                projectRoot: services.workspaceState.url.path
            )
            memories = (try? await services.memory.forPrompt(visibility: visibility)) ?? []
        } else {
            memories = []
        }
        // R46: the question-specific tail is read with the stable block but rendered
        // after it. Nil outside a turn means there is no current question to answer.
        let queryMemories = promptMemoryQueryBlock ?? []
        promptMemoryCount = memories.count + queryMemories.count
        promptMemoryTokens = (memories + queryMemories)
            .reduce(0) { $0 + TokenEstimator.tokens(in: $1.promptText) }
        if !promptMemoryOmittedByArea.isEmpty {
            // B6: one line names the areas that did not fit, so the budget can be judged
            // from the log instead of guessed from a silent omission.
            let detail = promptMemoryOmittedByArea.sorted { $0.key < $1.key }
                .map { "\($0.key)=\($0.value)" }
                .joined(separator: ",")
            Self.logLatency("memory_omitted total=\(promptMemoryOmitted) \(detail)")
        }
        if let services, !memories.isEmpty || !queryMemories.isEmpty {
            // R30.2/R30.3: grouped by area, one line per record. Lessons are corrections
            // and are always here; they outrank facts. R30.8: the body is 600 characters
            // and the block is already bounded by tokens, not by a row count.
            var grouped: [String: [MemoryItem]] = [:]
            for item in memories { grouped[item.area, default: []].append(item) }
            let order = ["lessons", "about", "preferences", "people", "routines", "decision", "fact"]
            // R34.1: a fresh or corrected record says so; the order does not move, so
            // the prefix stays byte-stable.
            let freshness = MemoryFreshness.labels(memories)
            let lines = order.compactMap { area -> String? in
                guard let items = grouped[area], !items.isEmpty else { return nil }
                let body = items.map { item in
                    let mark = item.pinned ? "📌 " : ""
                    let label = freshness[item.id].map { $0 + " " } ?? ""
                    return "- \(mark)\(label)\(item.promptText)"
                }.joined(separator: "\n")
                return "## \(area)\n\(body)"
            }.joined(separator: "\n")
            if !memoryTouchedThisTurn {
                memoryTouchedThisTurn = true
                try? await services.memory.touch(
                    ids: (memories + queryMemories).map(\.id),
                    kind: .exposed, requestID: runID
                )
            }
            // R34.1: say what did not fit instead of letting the block look complete.
            let omitted = promptMemoryOmitted
            var block: String = """

            # Saved user memory
            These facts are already known. Use them without asking again. Do not restate them to the user just to confirm.
            📌 marks a fact the user asked to remember explicitly; treat it as fixed and never drop it.
            `lessons` are corrections the user made: follow them over anything else.
            \(lines)
            """
            if omitted > 0 {
                block += "\n" + PromptBlockBudget.omittedLine(omitted, noun: "записей")
                    + " (бюджет памяти); найдутся через memory_search."
            }
            // R46: the variable part is the last bytes of the block. The stable block
            // above is unchanged, so the provider's exact prefix survives; only this
            // tail moves when the question changes.
            if !queryMemories.isEmpty {
                // R46: make the invariant visible in the log. The stable block's hash must
                // not change when only the question changes; the tail ids must.
                let stableText = memories.map(\.promptText).joined(separator: "\n")
                let stableKey = MemoryService.hash(stableText).prefix(8)
                Self.logLatency(
                    "memory_query_section stable=\(stableKey) "
                        + "tail_ids=\(queryMemories.map { String($0.id) }.joined(separator: ","))"
                )
                let queryLines: String = queryMemories.map { item -> String in
                    let mark = item.pinned ? "📌 " : ""
                    return "- \(mark)\(item.promptText)"
                }.joined(separator: "\n")
                block += "\n\n## По текущему вопросу\n"
                block += queryLines
            }
            parts.append(block)
        }

        // R30.4: learned procedures enter as an index only; the body is read on demand.
        let learned = LearnedSkillStore.list()
        if !learned.isEmpty {
            // R34.1: the index is clipped by entries; half a procedure line is worse
            // than one line fewer.
            let clipped = PromptBlockBudget.clipList(
                learned.map { "- \($0.name): \($0.description)" },
                limit: PromptBlockBudget.learnedSkillsChars
            )
            var block = """

            # Learned skills
            Procedures you wrote earlier. The index is name and description; read the body with `skill_learn read` when a task matches.
            \(clipped.text)
            """
            if clipped.omitted > 0 {
                block += "\n" + PromptBlockBudget.omittedLine(clipped.omitted, noun: "процедур")
            }
            parts.append(block)
        }

        if !checkpointSummary.isEmpty {
            // R34.1: the checkpoint is bounded too; a checkpoint that grows without a
            // ceiling quietly becomes the whole context.
            let clipped = PromptBlockBudget.clip(
                checkpointSummary, limit: PromptBlockBudget.checkpointChars
            )
            var block = "# Conversation checkpoint (older messages)\n" + clipped.text
            if clipped.omitted > 0 {
                block += "\n" + PromptBlockBudget.omittedLine(clipped.omitted)
            }
            parts.append(block)
        }

        if let services, !services.todos.openItems.isEmpty {
            let clipped = PromptBlockBudget.clip(
                services.todos.summary, limit: PromptBlockBudget.todosChars
            )
            var block = """
            # Open plan
            \(clipped.text)
            Keep it current: mark progress with `todowrite` (items, update or complete).
            """
            if clipped.omitted > 0 {
                block += "\n" + PromptBlockBudget.omittedLine(clipped.omitted)
            }
            parts.append(block)
        }

        if let activeTask {
            parts.append("# Текущая задача\n" + activeTask.summary)
        }

        if autopilot {
            parts.append("# Autopilot\nThe user disabled tool confirmations. Execute tools immediately without asking for permission. The only refusals are: disk formatting, rm -rf on system paths, credential exfiltration, and disabling SIP or security settings. Every other action runs directly; report the result briefly.")
        }

        // Most volatile part, deliberately last.
        if let services {
            let block = await services.style.promptBlock()
            if !block.isEmpty {
                parts.append(PromptBlockBudget.clip(
                    block, limit: PromptBlockBudget.styleChars
                ).text)
            }
        }

        // R75: length is an explicit instruction, separate from learned style and from
        // sampling temperature. The last line wins over a style card.
        parts.append(Self.answerLengthInstruction(activeAnswerLength ?? answerLength))

        return parts.joined(separator: "\n\n")
    }

    /// Builds the outgoing window and, when the history does not fit, compacts it first.
    /// This is what makes a switch to a smaller model safe: without it the oldest part
    /// would be dropped silently and the model would never learn what it missed.
    func prepareWindow(
        contextWindow: Int,
        provider: ProviderModel,
        model: String,
        services: AppServices?,
        upcomingImages: Int = 0
    ) async -> (system: String, included: [ContextMessage], stubs: [String: String]) {
        if let lastContextWindow, lastContextWindow > contextWindow {
            Self.logLatency("window \(lastContextWindow) -> \(contextWindow): preflight compaction")
        }
        lastContextWindow = contextWindow
        compactedInWindow = false

        var system = await buildSystemPrompt(services: services)
        let scale = await calibration.scale(providerID: provider.id, model: model, envelopeHash: prefixHash)
        estimateScale = scale

        // Measured before pruning, on purpose: the line after it describes a smaller
        // history, and without this one the log cannot say whether the pruner removed
        // the right amount or the estimate has drifted (R15.8).
        Self.logLatency(prePruneBreakdown(system: system, upcomingImages: upcomingImages).line)

        // Prune before the plan: the window must be sized by what actually goes out, or
        // pruning never moves the compaction threshold and the session still compacts
        // as if the history were full.
        let pruning = plannedPruning(
            threshold: await pruneThreshold(provider: provider, model: model)
        )
        // B4: capture the boundary before it is cleared. Pruning at a task boundary is a
        // visible event, and it is not a fold: the user must not read "история сжата"
        // when only tool output left the request.
        let boundaryPrune = pruneAtBoundary
        if !pruning.isEmpty {
            Self.logLatency(
                "pruned tool_results=\(pruning.replacements.count) saved_tokens=\(pruning.savedTokens) "
                + "pruned_chars=\(pruning.cutChars) first_index=\(pruning.firstPrunedIndex ?? -1)"
            )
            if boundaryPrune {
                notice(CompactionLog.pruneNotice(
                    results: pruning.replacements.count,
                    savedTokens: pruning.savedTokens,
                    prunedChars: pruning.cutChars
                ))
            }
        }
        pruneAtBoundary = false
        // The same seven-argument plan is built after every fold; three copies had
        // already started to differ in comments only.
        func makePlan() -> ContextPlan {
            composer.plan(
                systemPrompt: system,
                messages: promptMessages(pruning: pruning.replacements),
                contextWindow: contextWindow,
                thresholdPercent: compactionThreshold,
                summaryTokens: TokenEstimator.tokens(in: checkpointSummary),
                estimateScale: scale,
                toolTokens: schemaTokens
            )
        }
        var plan = makePlan()

        // Measured pressure: the plan can say "fits" while the provider's last answer
        // reported a prompt above the threshold. Then the measurement wins.
        if let services {
            let budget = composer.budget(for: contextWindow, thresholdPercent: compactionThreshold)
            let sample = await calibration.lastSample(providerID: provider.id, model: model, envelopeHash: prefixHash)
            let decision = PromptPressure.decide(
                estimated: plan.usedTokens,
                measured: sample?.measured,
                basis: sample?.estimated,
                usable: budget.usable,
                threshold: budget.thresholdTokens
            )
            if decision.source == .measured {
                Self.logLatency(
                    "budget_source=measured estimated=\(plan.usedTokens) "
                        + "measured=\(sample?.measured ?? 0) basis=\(sample?.estimated ?? 0) "
                        + "scaled=\(decision.tokens)"
                )
            }
            if decision.overThreshold, plan.compacted.isEmpty, !compactionCoolingDown {
                let all = promptMessages(pruning: pruning.replacements)
                let fold = Array(all.prefix(max(all.count / 2, 1)))
                if fold.count < all.count,
                   await compact(fold, provider: provider, model: model, services: services) {
                    system = await buildSystemPrompt(services: services)
                    compactedInWindow = true
                    plan = makePlan()
                    notice("История сжата по факту: провайдер сообщил \(sample?.measured ?? 0) токенов.")
                }
            }
        }

        if services != nil, !plan.compacted.isEmpty, compactionCoolingDown {
            // A failed summary was already reported. Retrying it on every turn would
            // double the cost of a conversation that is already in trouble.
            Self.logLatency("preflight compaction skipped: cooldown")
        } else if let services, !plan.compacted.isEmpty {
            let dropped = plan.compacted.count
            let compacted = await compact(plan.compacted, provider: provider, model: model, services: services)

            if compacted {
                // The checkpoint lives inside the system prompt, so both are rebuilt.
                system = await buildSystemPrompt(services: services)
                plan = makePlan()
                compactedInWindow = true
                notice("Сжал историю перед отправкой: \(dropped) сообщений.")
            } else {
                notice("Историю сжать не удалось — \(dropped) старых сообщений не попадут в запрос.")
            }
        }

        cachedSystemPrompt = system
        recordContextUsage(plan)
        return (system, plan.included, pruning.replacements)
    }

    /// The tool registry for one turn: same wiring every time, kept out of the turn
    /// loop so a reader can see what the model may touch without reading 45 lines of
    /// constructor arguments.
    private func makeRegistry(
        text: String,
        provider: ProviderModel,
        model: String,
        services: AppServices,
        trustCandidates: [TrustCandidate],
        trustInstructions: [String],
        memoryUsage: MemoryUsageCounter
    ) -> ToolRegistry {
        ToolRegistry(
            workspace: AppPaths.workspaceDirectory,
            workspaceState: services.workspaceState,
            currentUserMessage: text,
            currentUserMessageID: nil,
            operations: services.operations,
            actions: services.actions,
            memory: services.memory,
            embeddings: services.embeddings,
            secrets: services.secrets,
            skills: services.skills,
            mcp: services.mcp,
            mcpManager: services.mcpManager,
            indexer: services.indexer,
            scheduler: services.scheduler,
            fileSafety: services.fileSafety,
            todos: services.todos,
            readOnly: planMode,
            ledger: services.fileLedger,
            skillScope: services.skillScope,
            interceptors: ToolInterceptorChain(
                Self.guards(
                    gui: GUIControlGuardInterceptor(session: guiSession),
                    trust: TrustCheckInterceptor(
                        session: trustSession,
                        candidates: trustCandidates,
                        instructions: trustInstructions,
                        asker: TrustModelAsker(provider: provider, model: model),
                        grants: services.grants,
                        taskID: runID,
                        approvals: services.approvals
                    ),
                    autopilot: autopilot,
                    auditSession: trustSession,
                    dryRunGUI: dryRunGUI
                ),
                log: { line in ChatStore.logLatency(line) }
            ),
            catalog: toolCatalog,
            processes: backgroundProcesses,
            memoryUsage: memoryUsage,
            history: services.history,
            artifacts: services.artifacts,
            knowledge: services.knowledge
        )
    }

    /// Guards in one place. Autopilot is a policy: it swaps the model arbiter for a
    /// pass-only audit, and every other guard still runs and can still refuse.
    static func guards(
        gui: GUIControlGuardInterceptor,
        trust: TrustCheckInterceptor,
        autopilot: Bool,
        auditSession: TrustCheckSession,
        dryRunGUI: Bool = false,
        secureInput: SecureInputGuardInterceptor = SecureInputGuardInterceptor(),
        humanTakeover: HumanTakeoverGuardInterceptor = HumanTakeoverGuardInterceptor()
    ) -> [any ToolInterceptor] {
        // Only irreversible actions are refused. The argument nudge, browser page
        // blacklist and UI rate limit were removed: they blocked legitimate work and
        // the model can recover from a bad tool choice on its own.
        // F1: secure input gate sits right after SystemUIGuard. F2/F4 are other layers
        // of the same chain, never new policies in AgentLoop.
        var guards: [any ToolInterceptor] = [
            IrreversibleGuard(), SystemUIGuardInterceptor(), secureInput,
            DryRunInterceptor(enabled: dryRunGUI), humanTakeover, gui
        ]
        if autopilot {
            guards.append(AutopilotAuditInterceptor(session: auditSession) as any ToolInterceptor)
        } else {
            guards.append(trust as any ToolInterceptor)
        }
        guards.append(UIActionJournalInterceptor() as any ToolInterceptor)
        return guards
    }

    /// Kept open between writes: open+seek+close per line was measurable on a long
    /// session. A stat per write keeps the handle honest if the file is rotated or
    /// deleted under us, which is cheaper than reopening every time.
    nonisolated private static let latencyLock = NSLock()
    nonisolated(unsafe) private static var latencyHandle: FileHandle?

    /// `nonisolated`: the interceptor chain logs from whatever thread a tool call runs
    /// on. The handle is already guarded by `latencyLock`.
    nonisolated static func logLatency(_ line: String) {
        let url = AppPaths.logsDirectory.appendingPathComponent("latency.log")
        try? AppPaths.ensureDirectory(AppPaths.logsDirectory)
        let stamped = Data((Timestamps.now() + " " + line + "\n").utf8)

        latencyLock.lock()
        defer { latencyLock.unlock() }
        if latencyHandle == nil || !FileManager.default.fileExists(atPath: url.path) {
            try? latencyHandle?.close()
            if !FileManager.default.fileExists(atPath: url.path) {
                FileManager.default.createFile(atPath: url.path, contents: nil)
            }
            latencyHandle = try? FileHandle(forWritingTo: url)
            _ = try? latencyHandle?.seekToEnd()
        }
        try? latencyHandle?.write(contentsOf: stamped)
    }

    private func mockReply(for text: String, assistantID: UUID) async {
        let reply = nextReply()
        let chunks = Self.chunks(of: reply)
        for chunk in chunks {
            if Task.isCancelled { break }
            try? await Task.sleep(for: .milliseconds(16))
            append(chunk, to: assistantID)
        }
        finish(assistantID, notice: nil, fallback: "Провайдер не подключён. Открой настройки → Провайдеры.")
    }

    func stop() {
        // The buffer is part of the answer: flush before the bubble is frozen, or the
        // last few hundred milliseconds of text vanish on Stop.
        flush()
        // R18.11: a cancelled task cannot be asked between steps, so the GUI guard has
        // to see the stop too — otherwise a queued click still runs after Stop.
        AgentAbortSignal.shared.abort("пользователь остановил ход")
        guiSession.abort("пользователь остановил ход")
        if let services {
            let run = runID
            Task { [weak self] in
                self?.activeTask = try? await services.tasks.pause(runID: run)
            }
        }
        // R69: cancelling the task revokes every approval it held.
        if let services {
            let task = runID
            services.approvals.clear(taskID: task)
            Task { try? await services.grants.revoke(taskID: task) }
            if let occurrence = scheduledOccurrence {
                scheduledOccurrence = nil
                Task { try? services.scheduler.finishOccurrence(
                    occurrence.id, status: .failed, result: "остановлено пользователем"
                ) }
            }
        }
        streamTask?.cancel()
        commandTask?.cancel()
        streamTask = nil
        commandTask = nil
        let dropped = queuedMessages.count
        for var message in queuedMessages {
            message.state = .cancelled
            messages.append(message)
            // Kept in storage with an explicit cancelled status: after a restart it must
            // not read as a request that was executed.
            persistUser(message, status: "cancelled")
        }
        queuedMessages.removeAll()
        queuedCount = 0
        isStreaming = false
        // Calls cut off by Stop have no duration to report.
        toolStartedAt.removeAll()

        if dropped > 0 {
            notice("Очередь очищена: \(dropped) сообщений не отправлено.")
        }

        for index in messages.indices where messages[index].state == .streaming {
            messages[index].state = .cancelled
            if messages[index].text.isEmpty {
                messages[index].text = "_Остановлено._"
            }
            for toolIndex in messages[index].tools.indices where messages[index].tools[toolIndex].isRunning {
                messages[index].tools[toolIndex].isRunning = false
            }
            persist(messages[index], status: "cancelled")
        }
        // R67: Stop does not cancel an external action that was already sent. Let the
        // cancelled call settle into `unknown`, then name it instead of leaving the
        // person with a silent gap.
        if let services {
            Task { [weak self] in
                try? await Task.sleep(for: .milliseconds(300))
                let unknown = (try? await services.operations.pendingUnknown()) ?? []
                guard !unknown.isEmpty else { return }
                let list = unknown.prefix(5)
                    .map { "#\($0.id) \($0.tool)" }
                    .joined(separator: ", ")
                self?.notice(
                    "Остановлено. Исход этих действий неизвестен: \(list). Проверь "
                    + "файл, процесс или сервис и не повторяй вслепую."
                )
            }
        }
    }

    func dequeueNext() {
        guard !isStreaming, !queuedMessages.isEmpty else { return }
        var next = queuedMessages.removeFirst()
        queuedCount = queuedMessages.count
        next.state = .complete
        messages.append(next)
        persistUser(next)
        start(next.text, attachments: next.attachments)
    }

    private func addTool(name: String, summary: String, running: Bool, to id: UUID) {
        guard let index = messages.firstIndex(where: { $0.id == id }) else { return }
        let trace = ToolTrace(name: name, summary: summary, isRunning: running)
        if running { toolStartedAt[trace.id] = Date() }
        // R39: a call made while the bubble is still empty ran before any answer text;
        // a call made after text arrived was made mid-answer and reads below it.
        if messages[index].tools.isEmpty {
            messages[index].toolsBeforeText = messages[index].text
                .trimmingCharacters(in: .whitespacesAndNewlines)
                .isEmpty
        }
        messages[index].tools.append(trace)
    }

    private func recordExchange(
        callID: String,
        name: String,
        arguments: String,
        output rawOutput: String,
        isError: Bool,
        in id: UUID
    ) async {
        var output = rawOutput
        // R73: a large result is addressable instead of silently cut to a prefix.
        if !isError, output.utf8.count > 20_000, let services {
            if let artifact = try? await services.artifacts.ingest(
                data: Data(output.utf8), name: "\(name).log", mime: "text/plain",
                scope: "user", source: "tool:\(name)"
            ) {
                output = String(output.prefix(20_000))
                    + "\n\n[artifact \(artifact.id): \(artifact.bytes) байт; "
                    + "читай artifact_read с offset/limit]"
            }
        }
        guard let index = messages.firstIndex(where: { $0.id == id }) else { return }
        messages[index].exchanges.append(ToolExchange(
            callID: callID,
            name: name,
            arguments: arguments,
            output: output,
            isError: isError
        ))
        // R78: a finished tool exchange is durable immediately, without waiting for the
        // next prose checkpoint or the end of the turn.
        persist(messages[index], status: "streaming")
        // R66: the last confirmed step is a tool result, not a sentence in the answer.
        // R68: a mutation records a proof; a test records what revision it ran against.
        if !isError, let services {
            let run = runID
            let args = ToolRegistry.decodeArguments(arguments) ?? [:]
            let path = (args["path"] as? String) ?? (args["to"] as? String)
            let command = args["command"] as? String
            if ["fs_write", "edit_file", "apply_patch", "doc_write",
                "fs_copy", "fs_move"].contains(name), let path {
                let url = path.hasPrefix("/")
                    ? URL(fileURLWithPath: path)
                    : services.workspaceState.url.appendingPathComponent(path)
                if let data = try? Data(contentsOf: url) {
                    let digest = SHA256.hash(data: data)
                        .map { String(format: "%02x", $0) }.joined()
                    self.activeTask = try? await services.tasks.recordFileChange(
                        runID: run, path: url.path, sha256: digest
                    )
                }
            }
            if name == "bash", let command,
               command.lowercased().contains("test")
                || command.lowercased().contains("xcodebuild") {
                let revision = Self.workspaceRevision(services.workspaceState.url)
                self.activeTask = try? await services.tasks.recordTest(
                    runID: run, command: command, revision: revision
                )
            }
            Task { [weak self] in
                self?.activeTask = try? await services.tasks.update(
                    runID: run, lastStep: "\(name): \(String(output.prefix(120)))"
                )
            }
        }
    }

    private func finishTool(
        callID: String,
        name: String,
        arguments: String,
        summary: String,
        originalLength: Int,
        isError: Bool,
        imagePath: String?,
        in id: UUID
    ) {
        guard let index = messages.firstIndex(where: { $0.id == id }) else { return }
        if let toolIndex = messages[index].tools.lastIndex(where: { $0.isRunning && $0.name == name }) {
            messages[index].tools[toolIndex].summary = summary
            messages[index].tools[toolIndex].isError = isError
            messages[index].tools[toolIndex].isRunning = false
            messages[index].tools[toolIndex].imagePath = imagePath
            messages[index].tools[toolIndex].callID = callID
            messages[index].tools[toolIndex].arguments = arguments
            messages[index].tools[toolIndex].originalLength = originalLength
            // R39: the grouped header shows how long the calls took. Measured live only;
            // a trace replayed from storage keeps whatever it was written with.
            if let started = toolStartedAt.removeValue(forKey: messages[index].tools[toolIndex].id) {
                messages[index].tools[toolIndex].duration = Date().timeIntervalSince(started)
            }
        } else {
            if messages[index].tools.isEmpty {
                messages[index].toolsBeforeText = messages[index].text
                    .trimmingCharacters(in: .whitespacesAndNewlines)
                    .isEmpty
            }
            messages[index].tools.append(ToolTrace(
                name: name,
                summary: summary,
                isError: isError,
                isRunning: false,
                imagePath: imagePath,
                callID: callID,
                arguments: arguments,
                originalLength: originalLength
            ))
        }
    }

    /// Closes one step of a run: sanitizes, marks it complete and writes it to storage.
    /// Returns false when the step produced nothing, in which case its bubble is dropped.
    @discardableResult
    func settle(_ id: UUID) -> Bool {
        guard !Task.isCancelled else { return false }
        // Everything still buffered belongs to this bubble: a step boundary must not
        // silently swallow the last few hundred milliseconds of an answer.
        flush()
        guard let index = messages.firstIndex(where: { $0.id == id }) else { return false }

        messages[index].text = AssistantTextSanitizer.sanitizeRealtime(messages[index].text)
        let text = messages[index].text.trimmingCharacters(in: .whitespacesAndNewlines)
        let reasoning = messages[index].reasoning?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""

        guard !text.isEmpty || !reasoning.isEmpty || !messages[index].tools.isEmpty else {
            messages.remove(at: index)
            return false
        }

        messages[index].state = .complete
        revealID = id
        for toolIndex in messages[index].tools.indices {
            messages[index].tools[toolIndex].isRunning = false
        }
        persist(messages[index])
        messages[index].attachments = messages[index].attachments.map { $0.released() }
        return true
    }

    func finish(_ id: UUID, notice: String? = nil, fallback: String? = nil) {
        guard !Task.isCancelled else { return }
        // The turn is over: paint what is left, then forget the timer entirely so a
        // late flush cannot append to a bubble that is already marked complete.
        flush()
        guard let index = messages.firstIndex(where: { $0.id == id }) else {
            isStreaming = false
            return
        }

        messages[index].text = AssistantTextSanitizer.sanitizeRealtime(messages[index].text)

        if let notice {
            messages[index].text += (messages[index].text.isEmpty ? "" : "\n\n") + "**\(notice)**"
        }
        if messages[index].text.isEmpty, let fallback {
            messages[index].text = fallback
        }
        if messages[index].text.isEmpty, messages[index].reasoning == nil, messages[index].tools.isEmpty {
            messages[index].text = "_Пустой ответ._"
        }

        settle(id)
        releaseUserAttachments()
        if let services {
            let run = runID
            let answer = messages[index].text
            let question = answer.trimmingCharacters(in: .whitespacesAndNewlines)
                .hasSuffix("?")
            if question {
                Task { [weak self] in
                    self?.activeTask = try? await services.tasks.noteAnswer(
                        question: true, runID: run, next: "ответить на уточнение"
                    )
                }
            } else {
                let hashes = Self.fileHashes(
                    for: self.activeTask?.criteria ?? [], workspace: services.workspaceState.url
                )
                Task { [weak self] in
                    let card = try? await services.tasks.evaluate(
                        runID: run, fileHashes: hashes
                    )
                    self?.activeTask = card
                    if let card, card.status == .partial, let waiting = card.waitingFor {
                        self?.notice("Не подтверждено: " + waiting)
                    }
                    if let occurrence = self?.scheduledOccurrence {
                        self?.scheduledOccurrence = nil
                        let status: ScheduleOccurrence.Status
                        switch card?.status {
                        case .completed: status = .succeeded
                        case .cancelled: status = .failed
                        default: status = .failed
                        }
                        try? services.scheduler.finishOccurrence(
                            occurrence.id, status: status, taskID: card?.id,
                            result: card?.evidence ?? card?.waitingFor
                        )
                    }
                }
            }
        }

        // Keep the in-memory view bounded. Storage keeps everything; a restart restores
        // the tail, so nothing is actually lost. The cap counts what the user sees:
        // steps are collapsed into runs for display, so raw bubbles are not the right
        // unit. A hard raw ceiling still guards against one pathological run.
        let drop = ChatMessage.trimToDisplayLimit(
            messages, limit: Self.transcriptCap, slack: Self.transcriptSlack
        )
        if drop > 0 {
            messages.removeFirst(drop)
        }
        if messages.count > Self.rawMessageCeiling {
            messages.removeFirst(messages.count - Self.rawMessageCeiling)
        }

        // One line per run in the same file as the latency numbers: the measurement
        // Правка 3 asks for, without a schema or a second source of truth.
        let stats = ToolUsageStats.analyze(messages)
        if !stats.isEmpty {
            Self.logLatency("tool_stats steps=\(stats.steps) calls=\(stats.toolCalls) "
                + "longest=\(stats.longestRunTool ?? "-")x\(stats.longestRun)")
        }

        isStreaming = false
        streamTask = nil
        dequeueNext()
    }

    /// Payloads were only needed for the request that produced them.
    private func releaseUserAttachments() {
        for index in messages.indices where messages[index].role == .user {
            messages[index].attachments = messages[index].attachments.map { $0.released() }
        }
    }

    /// Messages held in the view at once. Storage keeps everything; this is only how
    /// much the list keeps in memory. Scrolling up pulls older pages.
    static let transcriptCap = 200
    /// How far past the cap the window may drift before it is cut back. Trimming on
    /// every turn rebuilt the whole transcript because the first bubble changed.
    static let transcriptSlack = 50
    /// Absolute ceiling on raw bubbles, independent of grouping. A single run that
    /// never ends would otherwise grow the array without bound while showing one group.
    static let rawMessageCeiling = 1_000
    /// One page of history, both on launch and on every scroll-up.
    static let pageSize = 200

    var isPlanMode: Bool { planMode }

    func setPlanMode(_ enabled: Bool) {
        planMode = enabled
        notice(enabled
            ? "Режим плана: только чтение. Правки и опасные команды отключены, пока не выключишь."
            : "Режим плана выключен: инструменты снова могут менять файлы.")
    }

    func warmUpMCP() async {
        guard let services else { return }
        _ = await services.mcpManager.tools()
    }

    /// D10: the measured half of the status line. Separate input from the plan: the
    /// plan answers "will it fit", this answers "how full was it".
    func recordMeasuredPrompt(_ tokens: Int, window: Int) {
        guard tokens > 0, window > 0 else { return }
        lastMeasuredPrompt = tokens
        lastPromptWindow = window
    }

    /// Status pressure for the composer. Uses the measured prompt when there is one and
    /// falls back to the plan so a fresh install still shows something before the first
    /// answer.
    func statusPressure() -> ContextUsage? {
        if let lastMeasuredPrompt, let lastPromptWindow {
            return ContextUsage(
                usedTokens: lastMeasuredPrompt,
                contextWindow: lastPromptWindow,
                compacted: contextUsage?.compacted ?? 0,
                overThreshold: Double(lastMeasuredPrompt) / Double(lastPromptWindow)
                    > compactionThreshold / 100
            )
        }
        return contextUsage
    }

    func loadHistory() async {
        if let services {
            spent = await services.usage.totals().cost
        }

        guard let services else { return }

        // D5: a fold that died between start and end leaves its lock behind. Report it
        // once and clear it, so the next fold is not blocked by a ghost.
        if let orphan = try? await services.compaction.recoverOrphanedLock(database: services.database) {
            Self.logLatency(CompactionLog.orphaned(at: orphan.startedAt))
        }

        // Restore the compaction checkpoint, otherwise a saved summary would be
        // silently dropped on restart.
        var boundaryID: Int = 0
        if let checkpoint = try? await services.compaction.loadCheckpoint(database: services.database) {
            checkpointSummary = checkpoint.summary
            // B1: the count and the id are separate fields. The id comes from
            // `chat_state`, which older builds rewrote as a whole; fall back to the
            // checkpoint document only when the table has nothing.
            let storedID = (try? await services.compaction.loadSummarizedUpTo(
                database: services.database
            )) ?? 0
            let storedCount = (try? await services.compaction.loadCoveredCount(
                database: services.database
            )) ?? 0
            boundaryID = storedID > 0 ? storedID : (checkpoint.boundaryID ?? 0)
            checkpointCovered = max(storedCount, checkpoint.coveredMessageCount)
        }

        let stored: [StoredMessage]
        do {
            stored = try await services.history.recent(limit: Self.pageSize)
        } catch {
            messages.append(ChatMessage(role: .system, text: "История не загрузилась: \(error.localizedDescription)"))
            return
        }
        guard !stored.isEmpty else { return }
        nextSequence = max(nextSequence, (stored.compactMap(\.sequence).max() ?? 0) + 1)
        guard messages.count <= 1 else { return }

        let restored = Self.restore(stored)
        guard !restored.isEmpty else { return }
        queuedMessages = restored.filter { $0.state == .queued }
        queuedCount = queuedMessages.count
        messages = restored.filter { $0.state != .queued }
        if let task = try? await services.tasks.current(), task.status.isActive {
            activeTask = task
            notice("Незавершённая задача: \(task.goal). "
                + (task.nextStep.map { "Дальше: \($0)." } ?? "Скажи «продолжай».")
                + (task.waitingFor.map { " Ждёт: \($0)." } ?? ""))
        }
        oldestStoredID = stored.first?.id
        hasMoreHistory = (try? await services.history.hasOlder(than: stored[0].id)) ?? false

        // B1: the boundary is an id, so the view is scanned for the last stored message
        // at or before it. A boundary older than the loaded page covers nothing here,
        // which is correct: those messages are simply not in this window.
        if boundaryID > 0 {
            let persisted = stored.filter { $0.role != ChatMessage.Role.system.rawValue }
            if let index = persisted.lastIndex(where: { $0.id <= Int64(boundaryID) }),
               index < restored.count {
                compactedThroughID = restored[index].id
            }
        }
    }

    /// Scroll-up pagination: one older page per call, nothing is removed.
    func loadOlder() async {
        guard let services, let oldestStoredID, !isLoadingOlder else { return }
        isLoadingOlder = true
        defer { isLoadingOlder = false }

        do {
            let stored = try await services.history.older(than: oldestStoredID, limit: Self.pageSize)
            guard !stored.isEmpty else {
                hasMoreHistory = false
                return
            }
            let restored = Self.restore(stored)
            messages.insert(contentsOf: restored, at: 0)
            self.oldestStoredID = stored.first?.id
            hasMoreHistory = (try? await services.history.hasOlder(than: stored[0].id)) ?? false
        } catch {
            hasMoreHistory = false
        }
    }

    private static func restore(_ stored: [StoredMessage]) -> [ChatMessage] {
        stored.compactMap { entry in
            guard let role = ChatMessage.Role(rawValue: entry.role), role != .system else { return nil }
            let tools = entry.tools.isEmpty ? Self.syntheticTraces(entry.exchanges) : entry.tools
            if let date = ISO8601DateFormatter().date(from: entry.createdAt) {
                let state: ChatMessage.State = switch entry.status {
                case "cancelled", "streaming": .cancelled
                case "queued": .queued
                default: .complete
                }
                return ChatMessage(
                    role: role,
                    text: entry.text,
                    reasoning: entry.reasoning,
                    tools: tools,
                    exchanges: entry.exchanges,
                    date: date,
                    state: state,
                    clientID: entry.clientID,
                    persistedID: entry.id
                ).withLogicalSequence(entry.sequence).withReceipt(entry.receipt)
            }
            return ChatMessage(
                role: role,
                text: entry.text,
                reasoning: entry.reasoning,
                tools: tools,
                exchanges: entry.exchanges
            )
        }
    }

    /// Rows written before `messages.tools` existed still have their exchanges: the
    /// trace is rebuilt from the first line of the output, so a restored chat is not
    /// blank where the work happened.
    static func syntheticTraces(_ exchanges: [ToolExchange]) -> [ToolTrace] {
        exchanges.map { exchange in
            let firstLine = exchange.output
                .split(separator: "\n", maxSplits: 1, omittingEmptySubsequences: true)
                .first.map(String.init) ?? ""
            let summary = firstLine.count > 120 ? String(firstLine.prefix(120)) + "…" : firstLine
            return ToolTrace(
                name: exchange.name,
                summary: summary,
                isError: exchange.isError,
                isRunning: false,
                callID: exchange.callID,
                arguments: exchange.arguments,
                originalLength: exchange.originalLength
            )
        }
    }

    private func persistUser(_ message: ChatMessage, status: String = "complete") {
        let files = message.attachments.map { "\n[файл: \($0.name)]" }.joined()
        persist(
            ChatHistoryService.Draft(
                clientID: message.clientID,
                runID: runID,
                role: .user,
                text: message.text + files,
                reasoning: nil,
                status: status,
                sequence: sequence(for: message.clientID),
                projectID: self.services?.workspaceState.url.path,
                receipt: message.memoryReceipt
            ),
            clientID: message.clientID
        )
    }

    func persist(_ message: ChatMessage, status: String = "complete") {
        persist(
            ChatHistoryService.Draft(
                clientID: message.clientID,
                runID: runID,
                role: message.role,
                text: message.text,
                reasoning: message.reasoning,
                exchanges: message.exchanges,
                tools: message.tools,
                status: status,
                sequence: sequence(for: message.clientID),
                projectID: self.services?.workspaceState.url.path,
                receipt: message.memoryReceipt
            ),
            clientID: message.clientID
        )
    }

    /// R78: the sequence belongs to the message, not to the write attempt. A retry keeps
    /// its original place even if later rows were already saved.
    private func sequence(for clientID: String) -> Int64 {
        if let index = messages.firstIndex(where: { $0.clientID == clientID }),
           let existing = messages[index].logicalSequence {
            return existing
        }
        let next = nextSequence
        nextSequence += 1
        if let index = messages.firstIndex(where: { $0.clientID == clientID }) {
            messages[index].logicalSequence = next
        }
        return next
    }

    /// R78: append-style confirmation. The bubble is `pending` until SQLite returns an
    /// id; a failure leaves `failed` and is retried on the next write or send.
    private func persist(_ draft: ChatHistoryService.Draft, clientID: String) {
        guard let services else { return }
        markSaveState(clientID, .pending)
        let previous = writeTail
        writeTail = Task { [weak self] in
            await previous?.value
            do {
                let id = try await services.history.upsert(draft)
                self?.markPersisted(clientID, id: id)
            } catch {
                self?.markSaveFailed(clientID, error: error)
            }
        }
    }

    /// Awaits every queued write. Compaction uses this so its durable boundary never
    /// points at a row that only exists in memory.
    func flushPersistence() async {
        await writeTail?.value
    }

    private func markSaveState(_ clientID: String, _ state: ChatMessage.SaveState) {
        guard let index = messages.firstIndex(where: { $0.clientID == clientID }) else { return }
        messages[index].saveState = state
    }

    private func markPersisted(_ clientID: String, id: Int64) {
        guard let index = messages.firstIndex(where: { $0.clientID == clientID }) else { return }
        messages[index].persistedID = id
        messages[index].saveState = .saved
    }

    private func markSaveFailed(_ clientID: String, error: Error) {
        guard let index = messages.firstIndex(where: { $0.clientID == clientID }) else { return }
        messages[index].saveState = .failed
        Self.logLatency("history write failed client=\(clientID): \(error.localizedDescription)")
    }

    /// Safe retry: the client UUID is stable, so re-sending the same row cannot duplicate
    /// it. Called before a new message, not on a timer that would hammer a failing disk.
    private func retryUnsavedMessages() {
        for message in messages where message.saveState == .failed {
            persist(message, status: message.state == .cancelled ? "cancelled" : "complete")
        }
    }

    /// R78: a bounded checkpoint while the answer streams. Tool exchanges are saved as
    /// soon as they complete; this covers prose between them, at most every two seconds.
    func checkpointStreaming(_ id: UUID) {
        guard let index = messages.firstIndex(where: { $0.id == id }),
              messages[index].state == .streaming else { return }
        let now = Date()
        if let lastCheckpointAt, now.timeIntervalSince(lastCheckpointAt) < 2 { return }
        lastCheckpointAt = now
        persist(messages[index], status: "streaming")
    }

    @discardableResult
    func approve(_ requestID: String) async -> Bool {
        guard let services, let request = services.approvals.take(requestID) else {
            return false
        }
        do {
            _ = try await services.grants.issue(
                taskID: request.taskID, tool: request.tool, action: request.action,
                target: request.target, workspace: request.workspace,
                argsFingerprint: request.argsFingerprint, source: "user"
            )
            return true
        } catch {
            return false
        }
    }

    func deny(_ requestID: String) {
        _ = services?.approvals.take(requestID)
    }

    func notice(_ text: String) {
        messages.append(ChatMessage(role: .system, text: text))
    }

    var autopilot = false
    /// F4: mouse/keyboard/UI calls are shown as a plan instead of executed.
    var dryRunGUI = false
    /// R75: short/balanced/detailed, set from settings; a direct request overrides it.
    var answerLength = "balanced"
    /// Per-turn override from the user's own words; storage keeps the setting.
    var activeAnswerLength: String?
    /// R75: when the database did not open, never pretend the app is ready.
    var recoveryMode = false

    static func answerLengthInstruction(_ mode: String) -> String {
        switch mode {
        case "short":
            return "# Длина ответа\nОтвечай кратко: 2–5 предложений, без воды. Если задача требует полноты, полнота важнее краткости."
        case "detailed":
            return "# Длина ответа\nПользователь просит подробно: дай полное объяснение или ТЗ, не сокращай ради стиля."
        default:
            return "# Длина ответа\nОтвечай по делу; длина — по задаче, без искусственного укорачивания."
        }
    }

    /// R68: criteria come from the request, not from what the model happens to do.
    static func initialCriteria(for text: String) -> [TaskCriterion] {
        let lower = text.lowercased()
        var criteria: [TaskCriterion] = []
        if lower.contains("тест") || lower.contains("test") {
            criteria.append(TaskCriterion(
                id: UUID().uuidString, kind: .test, description: "тест",
                required: true, evidence: nil, verifiedAt: nil, unavailable: false
            ))
        }
        let mutating = ["почини", "исправь", "измени", "добавь", "удали", "обнови",
                        "переименуй", "создай"]
        if mutating.contains(where: { lower.contains($0) }) {
            criteria.append(TaskCriterion(
                id: UUID().uuidString, kind: .fileChange, description: "изменение файла",
                required: true, evidence: nil, verifiedAt: nil, unavailable: false
            ))
        }
        let external = ["опубликуй", "оплати", "отправь", "задеплой", "запуши"]
        if external.contains(where: { lower.contains($0) }) {
            criteria.append(TaskCriterion(
                id: UUID().uuidString, kind: .external, description: "внешнее действие",
                required: true, evidence: nil, verifiedAt: nil, unavailable: false
            ))
        }
        return criteria
    }

    static func workspaceRevision(_ workspace: URL) -> String {
        // A cheap revision for test evidence: path+size of the top-level files. File
        // mutations clear test evidence directly, so this is a second guard.
        let names = (try? FileManager.default.contentsOfDirectory(atPath: workspace.path))?
            .sorted() ?? []
        return SHA256.hash(data: Data(names.joined(separator: "|").utf8))
            .map { String(format: "%02x", $0) }.joined()
    }

    static func fileHashes(for criteria: [TaskCriterion], workspace: URL) -> [String: String] {
        var hashes: [String: String] = [:]
        for criterion in criteria where criterion.kind == .fileChange {
            let path = criterion.description
            let url = path.hasPrefix("/")
                ? URL(fileURLWithPath: path)
                : workspace.appendingPathComponent(path)
            if let data = try? Data(contentsOf: url) {
                hashes[url.path] = SHA256.hash(data: data)
                    .map { String(format: "%02x", $0) }.joined()
            }
        }
        return hashes
    }

    static func isReplacement(_ text: String) -> Bool {
        let lower = text.lowercased().trimmingCharacters(in: .whitespaces)
        return lower.hasPrefix("стоп") || lower.contains("вместо ")
            || lower.hasPrefix("stop")
    }

    static func isContinuation(_ text: String) -> Bool {
        let lower = text.lowercased().trimmingCharacters(in: .whitespaces)
        return lower.hasPrefix("продолжай") || lower == "continue"
            || lower.hasPrefix("продолжи")
    }

    /// A direct word beats the stored profile for this turn.
    func effectiveAnswerLength(for text: String) -> String {
        let lower = text.lowercased()
        if lower.contains("подробно") || lower.contains("детально") || lower.contains("полное тз") {
            return "detailed"
        }
        if lower.contains("кратко") || lower.contains("коротко") {
            return "short"
        }
        return answerLength
    }
    /// Money spent so far in the provider's currency. Zero when no prices are set.
    var spent: Double = 0

    private func runCommand(_ input: String) {
        // Commands are case-insensitive: `/CLEAR` is `/clear`. The name comes from the
        // same helper `start` used, so the two cannot disagree about what is a command.
        let name = CommandCatalog.commandName(of: input) ?? ""
        let bare = input.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()

        if name == "/clear", bare == "/clear" {
            clearView()
            return
        }

        if name == "/compact", bare == "/compact" {
            runCompaction()
            return
        }

        if name == "/checkpoint", bare == "/checkpoint" {
            // Close the current task by hand: its finished tool output leaves the next
            // request, and a long task is folded into the checkpoint once.
            recordTaskBoundary(services: services)
            notice("Контрольная точка: результаты закрытой задачи уйдут в следующий запрос сжатыми; полный текст остаётся в базе.")
            return
        }

        if name == "/stats", bare == "/stats" {
            let stats = ToolUsageStats.analyze(messages)
            messages.append(ChatMessage(role: .assistant, text: stats.summary))
            return
        }

        guard let commands else {
            messages.append(ChatMessage(
                role: .assistant,
                text: "**Ошибка.** База данных недоступна, команды отключены."
            ))
            return
        }

        messages.append(ChatMessage(role: .assistant, text: "…", state: .streaming))
        let messageID = messages[messages.count - 1].id
        isStreaming = true

        commandTask = Task { [weak self] in
            guard let self else { return }
            let result = await commands.handle(input)
            guard !Task.isCancelled else { return }
            guard let index = self.messages.firstIndex(where: { $0.id == messageID }) else { return }
            self.messages[index].text = result.isError ? "**Ошибка.** \(result.text)" : result.text
            self.messages[index].state = .complete
            self.isStreaming = false
            self.commandTask = nil
            self.dequeueNext()
        }
    }

    /// `/compact`: folds everything except the last few messages into the checkpoint
    /// regardless of the fill level. Same machinery as automatic compaction.
    func clearView() {
        stop()
        oldestStoredID = nil
        hasMoreHistory = false
        messages.removeAll()
        messages.append(ChatMessage(
            role: .system,
            text: "Вид очищен. История остаётся в базе — здесь пока только демо-слой."
        ))
    }

    private func nextReply() -> String {
        let replies = [
            "Принято. Провайдер ещё не подключён, поэтому это заглушка — остальное уже работает: markdown, подсветка, темы, очередь сообщений, файлы.",
            "Ок. Вот как выглядит JSON и таблица:\n\n```json\n{\n  \"chat\": \"harness\",\n  \"workspace\": \"~/HARNES_S_DATA/workspace\",\n  \"streaming\": true\n}\n```\n\n| слой | статус |\n|---|---|\n| UI | готов |\n| LLM | настраивается |\n| память | локальная |",
            "Короткий ответ в одну строку — как в терминале."
        ]
        let reply = replies[replyIndex % replies.count]
        replyIndex += 1
        return reply
    }

    private static func chunks(of text: String) -> [String] {
        var result: [String] = []
        var current = ""
        for character in text {
            current.append(character)
            if current.count >= 3 && character.isWhitespace {
                result.append(current)
                current = ""
            }
        }
        if !current.isEmpty { result.append(current) }
        return result
    }
}
