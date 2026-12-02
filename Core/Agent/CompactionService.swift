import Foundation

/// Builds and persists conversation checkpoints when the window fills up.
/// The model writes the summary; storage keeps the checkpoint in `app_state`.
actor CompactionService {
    private let client = ProviderClient()

    /// One serialization format for the checkpoint: Codable, the same shape the rest of
    /// the app uses. Hand-built dictionaries drifted whenever a field was added.
    struct Checkpoint: Codable, Sendable {
        var summary: String
        var coveredMessageCount: Int
        var createdAt: String
        /// B1: the stored id of the last message folded into `summary`, not a count.
        /// The count lives in `coveredMessageCount`; mixing the two is what let the
        /// boundary run past the end of the history after a restart. Optional so
        /// checkpoints written before the column existed still decode.
        var summarizedUpTo: Int?

        enum CodingKeys: String, CodingKey {
            case summary
            case coveredMessageCount = "covered"
            case createdAt
            case summarizedUpTo = "summarized_up_to"
        }

        /// B1: only a legacy checkpoint (no id) falls back to the count. New code always
        /// writes the id.
        var boundaryID: Int? { summarizedUpTo }
        var isLegacy: Bool { summarizedUpTo == nil }
    }

    private static let key = "compaction.checkpoint"

    /// D5: written before `summarize`, removed after the boundary is saved. A process
    /// that dies mid-fold leaves the start without its pair, which is the only honest
    /// way to say "this attempt did not finish".
    struct Lock: Codable, Sendable, Equatable {
        var startedAt: String
        var turn: Int
        var pid: Int32
        /// Boundary at the moment the fold began: if it moved, the fold did land and
        /// only the cleanup was lost.
        var boundaryAtStart: Int

        enum CodingKeys: String, CodingKey {
            case startedAt = "started_at"
            case turn
            case pid
            case boundaryAtStart = "boundary_at_start"
        }
    }

    private static let lockKey = "compaction.lock"

    func loadLock(database: AppDatabase) throws -> Lock? {
        try database.queue.read { db in
            guard let raw = try AppStateStore.read(db, key: Self.lockKey),
                  let data = raw.data(using: .utf8) else { return nil }
            return try? JSONDecoder().decode(Lock.self, from: data)
        }
    }

    func beginLock(turn: Int, database: AppDatabase) throws {
        let lock = Lock(
            startedAt: Timestamps.now(),
            turn: turn,
            pid: ProcessInfo.processInfo.processIdentifier,
            boundaryAtStart: try loadSummarizedUpTo(database: database)
        )
        let data = try JSONEncoder().encode(lock)
        let raw = String(data: data, encoding: .utf8) ?? "{}"
        try database.queue.write { db in
            try AppStateStore.write(db, key: Self.lockKey, value: raw)
        }
    }

    func clearLock(database: AppDatabase) throws {
        try database.queue.write { db in
            try AppStateStore.delete(db, key: Self.lockKey)
        }
    }

    /// Returns the orphaned lock, if any, and always clears it: an old start must not
    /// block the next fold forever.
    func recoverOrphanedLock(database: AppDatabase) throws -> Lock? {
        guard let lock = try loadLock(database: database) else { return nil }
        let boundary = try loadSummarizedUpTo(database: database)
        try clearLock(database: database)
        // The fold landed and only the cleanup was lost: nothing to report.
        return boundary == lock.boundaryAtStart ? lock : nil
    }

    func loadCheckpoint(database: AppDatabase) throws -> Checkpoint? {
        try database.queue.read { db in
            guard let raw = try AppStateStore.read(db, key: Self.key),
                  let data = raw.data(using: .utf8) else {
                return nil
            }
            return try? JSONDecoder().decode(Checkpoint.self, from: data)
        }
    }

    func saveCheckpoint(_ checkpoint: Checkpoint, database: AppDatabase) throws {
        let data = try JSONEncoder().encode(checkpoint)
        let raw = String(data: data, encoding: .utf8) ?? "{}"

        try database.queue.write { db in
            try AppStateStore.write(db, key: Self.key, value: raw)
            if let boundary = checkpoint.summarizedUpTo {
                try db.execute(sql: """
                    INSERT INTO chat_state (id, summarized_up_to, covered_message_count, updated_at)
                    VALUES (1, ?, ?, ?)
                    ON CONFLICT(id) DO UPDATE SET
                        summarized_up_to = excluded.summarized_up_to,
                        covered_message_count = excluded.covered_message_count,
                        updated_at = excluded.updated_at
                    """, arguments: [boundary, checkpoint.coveredMessageCount, checkpoint.createdAt])
            }
        }
    }

    /// M33: the boundary is also kept in its own table. The checkpoint JSON is a
    /// document that older versions rewrite as a whole; the pointer has to survive that
    /// and stay queryable on its own.
    func loadSummarizedUpTo(database: AppDatabase) throws -> Int {
        try database.queue.read { db in
            try Int.fetchOne(
                db, sql: "SELECT summarized_up_to FROM chat_state WHERE id = 1"
            ) ?? 0
        }
    }

    /// B1: `boundary` is a stored message id, never a count.
    func saveSummarizedUpTo(_ boundary: Int, database: AppDatabase) throws {
        try database.queue.write { db in
            try db.execute(sql: """
                INSERT INTO chat_state (id, summarized_up_to, updated_at) VALUES (1, ?, ?)
                ON CONFLICT(id) DO UPDATE SET
                    summarized_up_to = excluded.summarized_up_to,
                    updated_at = excluded.updated_at
                """, arguments: [boundary, Timestamps.now()])
        }
    }

    func loadCoveredCount(database: AppDatabase) throws -> Int {
        try database.queue.read { db in
            try Int.fetchOne(
                db, sql: "SELECT covered_message_count FROM chat_state WHERE id = 1"
            ) ?? 0
        }
    }

    func saveCoveredCount(_ count: Int, database: AppDatabase) throws {
        try database.queue.write { db in
            try db.execute(sql: """
                INSERT INTO chat_state (id, covered_message_count, updated_at) VALUES (1, ?, ?)
                ON CONFLICT(id) DO UPDATE SET
                    covered_message_count = excluded.covered_message_count,
                    updated_at = excluded.updated_at
                """, arguments: [count, Timestamps.now()])
        }
    }

    /// B1: the stored id of the `covered`-th message in insertion order — the same
    /// boundary the old count described, expressed as an id. Clamped to the newest id,
    /// so it can never point past the end of the history.
    func boundaryID(forCovered covered: Int, database: AppDatabase) throws -> Int {
        guard covered > 0 else { return 0 }
        return try database.queue.read { db in
            if let id = try Int.fetchOne(
                db, sql: "SELECT id FROM messages ORDER BY id ASC LIMIT 1 OFFSET ?",
                arguments: [covered - 1]
            ) {
                return id
            }
            return try Int.fetchOne(db, sql: "SELECT MAX(id) FROM messages") ?? 0
        }
    }

    /// B3: an assistant turn with no text carries nothing to summarize.
    ///
    /// More than half of the stored assistant rows are empty — a tool-call bubble keeps
    /// its exchanges but no prose. They must stay in the database (the prompt replays
    /// their tool calls) and must not reach the summarizer, where they cost tokens and
    /// blur the summary.
    static func summarizable(_ messages: [ContextMessage]) -> [ContextMessage] {
        messages.filter { message in
            if message.role == "assistant" {
                return !message.text.isEmpty || !message.extra.isEmpty
            }
            return true
        }
    }

    /// Groups messages so one summarization request stays well inside the window.
    /// A long history folded in one prompt would not fit the model it is being sent to.
    static func batches(_ messages: [ContextMessage], budget: Int = 24_000) -> [[ContextMessage]] {
        var result: [[ContextMessage]] = []
        var current: [ContextMessage] = []
        var used = 0

        for message in messages {
            // The transcript clips each message, so the cost per item is capped too.
            let cost = min(message.tokens, 1_400) + 8
            if !current.isEmpty, used + cost > budget {
                result.append(current)
                current = []
                used = 0
            }
            current.append(message)
            used += cost
        }

        if !current.isEmpty { result.append(current) }
        return result
    }

    /// Asks the model to fold `messages` into a compact factual summary, one batch at a
    /// time so the request always fits.
    func summarize(
        messages: [ContextMessage],
        provider: ProviderModel,
        model: String,
        previousSummary: String?,
        usage: UsageService? = nil
    ) async throws -> String {
        guard !messages.isEmpty else { return previousSummary ?? "" }

        // Bigger windows get bigger batches: the summary request must fit the model it
        // is sent to, but there is no reason to make twenty round-trips when ten would
        // do. The cap keeps a single request comfortably inside any modern window.
        // The summary needs room to be written: a batch that fills the window leaves
        // nothing for the answer and the summary loses its tail. 32k is the output floor
        // the reference compressors use; the rest of the window is input.
        let outputFloor = 32_000
        let available = max(provider.contextWindow - outputFloor, 8_000)
        let budget = max(8_000, min(60_000, available))

        var delta = ""
        for batch in Self.batches(messages, budget: budget) {
            // The old summary is context, not something to rewrite: the model is told to
            // describe only the new fragment, and the caller appends it verbatim (M33).
            let context = [previousSummary, delta]
                .compactMap { $0 }
                .filter { !$0.isEmpty }
                .joined(separator: "\n\n")
            let fragment = try await summarize(
                batch: batch,
                provider: provider,
                model: model,
                previousSummary: context.isEmpty ? nil : context,
                usage: usage
            )
            delta = Self.merge(previous: delta, delta: fragment)
        }
        return Self.merge(previous: previousSummary ?? "", delta: delta)
    }

    /// M33: the old summary is never re-summarized. It stays byte-identical and the new
    /// fragment is appended; only the new part is cut when the document reaches its
    /// ceiling. Rebuilding the whole text on every fold was what made the checkpoint
    /// drift from the conversation and invalidated the prompt prefix.
    static let summaryLimit = 24_000

    static func merge(previous: String, delta: String, limit: Int = summaryLimit) -> String {
        // R64: the new state is never silently dropped. Old text may be shortened, but
        // the delta that justifies advancing the coverage boundary must be present.
        let old = previous.trimmingCharacters(in: .whitespacesAndNewlines)
        let new = delta.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !new.isEmpty else { return previous }
        let separator = "\n\n---\n\n"
        guard !old.isEmpty else {
            guard new.count > limit else { return new }
            return String(new.suffix(limit)) + "\n…[старое начало сокращено: было \(new.count) символов]"
        }
        let roomForNew = max(1, limit - separator.count)
        if new.count >= roomForNew {
            return String(new.suffix(roomForNew))
                + "\n…[прежнее саммари сокращено: было \(old.count), новое состояние сохранено]"
        }
        let roomForOld = max(0, limit - separator.count - new.count)
        if old.count <= roomForOld {
            return old + separator + new
        }
        // Keep the beginning (goal/requirements) and the end (latest state); the middle
        // of an old summary is the safest part to drop.
        let headCount = max(0, roomForOld / 4)
        let tailCount = max(0, roomForOld - headCount)
        let kept = String(old.prefix(headCount))
            + "\n…[середина старого саммари сокращена]…\n"
            + String(old.suffix(tailCount))
        return String(kept.prefix(roomForOld)) + separator + new
    }

    /// Template the checkpoint must follow. Structure beats prose here: the next agent
    /// needs to know what is done, what is blocked and where the files are, and a free
    /// retelling loses exactly that first.
    static let summaryTemplate = """
    ## Цель
    - [одна-две фразы: чего хочет пользователь]

    ## Требования
    - [ограничения, предпочтения и границы, названные пользователем; иначе «нет»]

    ## Решения
    - [что уже решено и почему; иначе «нет»]

    ## Состояние работы
    ### Готово
    - [завершённое; иначе «нет»]
    ### В работе
    - [что делается сейчас; иначе «нет»]
    ### Блокеры
    - [что мешает и почему; иначе «нет»]

    ## Следующий шаг
    1. [упорядоченный список следующих действий; иначе «нет»]

    ## Важные файлы
    - `[путь]`: [почему важен]. Не больше 15, самые важные первыми.

    ## Важный контекст
    - [факты, без которых работу не продолжить и которые не восстановить из кода]
    """

    static let summaryRules = """
    Правила:
    - короткие однострочные пункты, без абзацев и вложенных списков;
    - сохраняй точные пути, имена символов, команды, тексты ошибок, URL и идентификаторы;
    - переноси только те вопросы и просьбы, которые ещё не закрыты; решённые не повторяй;
    - фиксируй состояние изменений: не закоммичено, закоммичено, запушено;
    - не упоминай сам процесс сжатия и не пиши, что контекст был сжат;
    - не больше 600 слов: это саммари читает агент, а не человек;
    - ничего не выдумывай; то, чего не было в диалоге, оставляй пустым.

    Отдельно про «Готово» и повторную работу:
    - в «Готово» попадает только то, что подтверждено результатом инструмента
      (файл записан, команда отработала, тесты прошли). Если действие заявлено, но
      подтверждения нет — это не «Готово», а «Блокеры» с пометкой «не проверено»;
    - в «Следующий шаг» не попадает то, что уже в «Готово». Иначе агент читает саммари,
      не видит там выполненного и начинает задачу заново — со стороны это выглядит как
      зацикливание;
    - если в диалоге уже была безуспешная попытка, её надо назвать в «Блокерах» вместе
      с текстом ошибки, чтобы новый шаг не повторил тот же путь вслепую.
    """

    /// One message of the summary transcript. Long pastes and code dumps are the bulk
    /// of an old conversation and the least useful part of it: keep the edges, drop the
    /// middle. The original stays in the database, so nothing is lost for good.
    static func clip(_ text: String, limit: Int = 2_000) -> String {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed.count > limit * 2 else { return trimmed }
        let head = String(trimmed.prefix(limit))
        let tail = String(trimmed.suffix(limit / 2))
        return head + "\n…[обрезано \(trimmed.count - limit - limit / 2) симв.]…\n" + tail
    }

    /// Prompt for one summarization request. Pure so the shape is testable without a
    /// network call.
    static func summaryPrompt(transcript: String, previous: String?) -> String {
        var prompt = """
        Сожми фрагмент диалога в структурированное саммари на русском. Это саммари получит
        другой агент, чтобы продолжить работу с того же места.

        Верни только секции из шаблона, без вступления и без пояснений.

        \(summaryTemplate)

        \(summaryRules)
        """

        if let previous, !previous.isEmpty {
            prompt += """


            Уже сохранённое саммари. НЕ переписывай, не сокращай и не повторяй его:
            оно останется в документе дословно. Опиши только новый фрагмент ниже,
            в тех же секциях шаблона. Не повторяй обёртки вроде <conversation-checkpoint>.

            \(previous)
            """
        }

        prompt += "\n\nФрагмент:\n\n\(transcript)"
        return prompt
    }

    private func summarize(
        batch: [ContextMessage],
        provider: ProviderModel,
        model: String,
        previousSummary: String?,
        usage: UsageService? = nil
    ) async throws -> String {
        let transcript = batch.map { message in
            let prose = "[\(message.role)] \(Self.clip(message.text))"
            guard !message.extra.isEmpty else { return prose }
            return prose + "\n"
                + UntrustedContent.wrap(
                    Self.clip(message.extra, limit: 1_200), source: "tool trace"
                )
        }.joined(separator: "\n\n")

        let prompt = Self.summaryPrompt(transcript: transcript, previous: previousSummary)

        var summary = ""
        let stream = client.stream(
            provider: provider,
            model: model,
            messages: [
                ProviderMessage(role: .system, content: "Ты сжимаешь историю диалога в структурированное саммари. Отвечай только секциями шаблона."),
                ProviderMessage(role: .user, content: prompt)
            ]
        )

        var promptTokens = 0
        var completionTokens = 0
        for try await event in stream {
            switch event {
            case .delta(let chunk): summary += chunk
            case .usage(let prompt, let completion, _, _):
                promptTokens = prompt
                completionTokens = completion
            default: break
            }
        }
        if let usage, promptTokens + completionTokens > 0 {
            await usage.add(
                promptTokens: promptTokens, completionTokens: completionTokens,
                cachedTokens: 0,
                cost: UsageService.cost(
                    promptTokens: promptTokens, completionTokens: completionTokens,
                    inputPrice: provider.inputPrice, outputPrice: provider.outputPrice
                ),
                basis: UsageService.basis(
                    inputPrice: provider.inputPrice, outputPrice: provider.outputPrice
                )
            )
        }

        let trimmed = summary.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            throw ProviderError.emptyResponse
        }

        // A summary that grows with every merge eventually costs more than it saves.
        // Keep the head, where the sections that matter live, and say so honestly.
        let limit = 16_000
        guard trimmed.count > limit else { return trimmed }
        return String(trimmed.prefix(limit)) + "\n\n…[саммари сокращено: было \(trimmed.count) символов]"
    }
}
