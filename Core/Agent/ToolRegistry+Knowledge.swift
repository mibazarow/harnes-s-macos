import Foundation
import CoreFoundation

extension ToolRegistry {
    /// R57: the default view is personal plus the current project. Another project or
    /// history is only reachable when the caller names it.
    func memoryVisibility(_ args: [String: Any]) -> MemoryVisibility {
        let scope = (args["scope"] as? String)?.lowercased() ?? "current"
        var visibility: MemoryVisibility
        switch scope {
        case "user", "personal":
            visibility = .personal
        case "all":
            visibility = .all
        case "project":
            let root = (args["project"] as? String).map { resolve($0).path } ?? workspace.path
            visibility = .project(root)
        default:
            visibility = .current(projectRoot: workspace.path)
        }
        visibility.includeHistory = Self.bool(args, "history") ?? false
        visibility.source = (args["source"] as? String)?.trimmingCharacters(in: .whitespaces)
        return visibility
    }

    /// One line per reveal, never the value.
    ///
    /// Working with production credentials needs a trail: when a secret was read and
    /// for which alias. The file is created 0600 next to the other logs.
    static func auditReveal(alias: String, workspace: URL) {
        let url = AppPaths.logsDirectory.appendingPathComponent("secrets-audit.log")
        try? AppPaths.ensureDirectory(AppPaths.logsDirectory)
        if !FileManager.default.fileExists(atPath: url.path) {
            FileManager.default.createFile(
                atPath: url.path, contents: nil, attributes: [.posixPermissions: 0o600]
            )
        }
        let line = "\(Timestamps.now()) reveal alias=\(alias) workspace=\(workspace.path)\n"
        if let handle = try? FileHandle(forWritingTo: url) {
            defer { try? handle.close() }
            _ = try? handle.seekToEnd()
            try? handle.write(contentsOf: Data(line.utf8))
        }
    }

// MARK: - Memory and indexing
    func indexWorkspace(_ args: [String: Any]) async -> ToolResult {
        guard let indexer else { return .fail("Индексатор недоступен") }
        let root = args["path"].flatMap { $0 as? String }.map(resolve) ?? workspace
        let progress = await indexer.index(root: root)

        // A second pass over an unchanged folder must not print a full report: only the
        // difference is useful, and it is what the model reads.
        if progress.filesChanged == 0 && progress.filesDeleted == 0 {
            var line = "Изменений нет: \(progress.filesSeen) файлов, ничего не менялось."
            if let error = progress.error { line += " Замечание: \(error)" }
            return .ok(line)
        }

        var lines = [
            "Изменено: \(progress.filesChanged), удалено: \(progress.filesDeleted), "
                + "векторов посчитано: \(progress.vectorsComputed)",
            "Фрагментов: \(progress.chunksIndexed), пропущено файлов: \(progress.skipped)"
        ]
        if let error = progress.error {
            lines.append("Замечание: \(error)")
        }
        return .ok(lines.joined(separator: "\n"))
    }

    func memoryAdd(_ args: [String: Any]) async throws -> ToolResult {
        guard let memory else { return .fail("Память недоступна") }
        guard let text = args["text"] as? String else { return .fail("text обязателен") }
        if let rawIDs = args["supersedes_id"] as? [Any] {
            guard let userMessage = currentUserMessage, !userMessage.isEmpty,
                  Self.bool(args, "confirm") == true else {
                return .fail("Свёртка требует сообщения пользователя и confirm: true после подтверждения id и текста сводки.")
            }
            let ids = rawIDs.compactMap { value -> Int64? in
                guard let number = value as? NSNumber,
                      CFGetTypeID(number) != CFBooleanGetTypeID(),
                      number.doubleValue == Double(number.int64Value), number.int64Value > 0 else { return nil }
                return number.int64Value
            }
            guard ids.count == rawIDs.count else { return .fail("supersedes_id: ожидается список целых положительных id.") }
            let item = try await memory.merge(ids: ids, into: text,
                                               allowPinned: Self.bool(args, "allow_pinned") == true)
            await MemoryIndexer.index(id: item.id, content: item.content, sink: embeddings)
            return .canonical(
                ["id": item.id, "content": item.content, "pinned": item.pinned],
                text: "Сведено в #\(item.id): \(item.content). Источники сохранены по id; "
                    + "резервная копия создана до свёртки."
            )
        }
        let pinned = Self.bool(args, "pinned") ?? false
        let kind = ((args["kind"] as? String) ?? "fact").lowercased()
        // R30.8: a correction is a lesson by definition, and `lessons` is the area the
        // prompt ranks above facts. Asking the model for both was a step it skipped.
        let area = kind == "lesson"
            ? "lessons"
            : ((args["area"] as? String)?.lowercased() ?? "fact")
        guard MemoryProvenance.areas.contains(area) else {
            return .fail("area: " + MemoryProvenance.areas.sorted().joined(separator: " | "))
        }
        let scopeArg = (args["scope"] as? String)?.lowercased() ?? "user"
        let scope = (scopeArg == "project" || scopeArg == "workspace") ? "project" : "user"
        let projectRoot = scope == "project" ? workspace.path : nil

        // R30.2: no quote, no record. The exception is an explicit "remember this", where
        // the command itself is the source. Tool results and model answers never qualify:
        // the only text checked is the user's own message for this turn.
        guard let userMessage = currentUserMessage, !userMessage.isEmpty else {
            return .fail("Память пишется только в ходе, начатом сообщением пользователя. "
                + "В фоновом прогоне источник цитаты отсутствует.")
        }
        if let source = args["source_message_id"] {
            let given = (source as? Int64).map(String.init) ?? (source as? Int).map(String.init)
                ?? (source as? String)
            if let given, let currentUserMessageID, given != String(currentUserMessageID) {
                return .fail("source_message_id указывает не на текущее сообщение пользователя. "
                    + "Цитата должна быть из него.")
            }
        }
        let quote: String
        if let raw = args["quote"] as? String, !raw.trimmingCharacters(in: .whitespaces).isEmpty {
            guard MemoryProvenance.verify(quote: raw, in: userMessage) else {
                return .fail("Цитата не найдена в текущем сообщении пользователя. "
                    + "Запись не создана: память не может опираться на ответ модели, "
                    + "результат инструмента или страницу.")
            }
            quote = MemoryProvenance.clamp(raw)
        } else if pinned {
            quote = MemoryProvenance.clamp(userMessage)
        } else {
            return .fail("memory_add требует дословную цитату из сообщения пользователя (quote) "
                + "или pinned: true, если пользователь прямо сказал «запомни».")
        }

        let supersedesID = (args["supersedes_id"] as? Int64)
            ?? (args["supersedes_id"] as? Int).map(Int64.init)
            ?? (args["supersedes_id"] as? String).flatMap(Int64.init)

        // B8: the same replacement may have been written by an attempt that then timed
        // out. Repeating it must not create a second row.
        if let supersedesID,
           let existing = try? await memory.replacement(content: text, supersedesID: supersedesID) {
            return .ok("Уже записано #\(existing.id): \(existing.content). "
                + "Повтор не создал новую строку.")
        }

        // R33.4: a deadline without a year cannot be compared with another deadline.
        if MemoryDeadline.needsFullDate(text: text, area: area) {
            return .fail(MemoryDeadline.refusal)
        }

        // R33.2: a restatement and a correction look the same to a similarity score.
        // Ask which one it is instead of merging silently — the user knows.
        if supersedesID == nil {
            let similar = (try? await memory.similar(
                text: text, area: area, scope: scope, workspaceRoot: projectRoot
            )) ?? []
            if let existing = similar.first {
                let others = similar.dropFirst().map { " #\($0.id)" }.joined()
                return .ok("Похоже на #\(existing.id) [\(existing.area)]: \(existing.content)"
                    + (others.isEmpty ? "" : " (ещё похожие:\(others))")
                    + ". Обновить его (supersedes_id: \(existing.id)) или создать новую? "
                    + "Пока ничего не записано.")
            }
        }

        // R33.1: "already released" without a command is a claim, not a fact. It is
        // still saved — the user said it — but out of the prompt and under GC.
        let verifiedCommand = (args["verified_command"] as? String)?
            .trimmingCharacters(in: .whitespacesAndNewlines)
        let claim = MemoryClaim.check(text: text, area: area, verifiedCommand: verifiedCommand)
        let unverified = claim == .unverified
        // R61: trust and priority are separate. An unverified claim keeps its normal
        // priority (critical still wins) and is marked by trust, not by importance=0.
        let critical = Self.bool(args, "critical") ?? false
        let importance = unverified ? 1 : (critical ? 2 : 1)
        let tags = unverified ? [MemoryClaim.unverifiedTag] : []

        let item = try await memory.add(
            text,
            kind: kind,
            scope: scope,
            tags: tags,
            pinned: pinned,
            area: area,
            workspaceRoot: projectRoot,
            quote: quote,
            quoteMessageID: currentUserMessageID.map(String.init),
            quoteVerified: true,
            supersedesID: supersedesID,
            importance: importance,
            trust: unverified ? "unverified" : "confirmed",
            localOnly: Self.bool(args, "local_only") ?? false
        )

        // R33.4: embed now, not at the next re-index. Best-effort: the record is
        // already saved and a missing model must not undo it.
        await MemoryIndexer.index(id: item.id, content: item.content, sink: embeddings)

        let mark = item.pinned ? " (закреплено)" : ""
        let replaced = supersedesID.map { " Заменил #\($0), старая запись осталась по id." } ?? ""
        let note = unverified
            ? " " + MemoryClaim.note(for: nil)
            : (verifiedCommand.map { " " + MemoryClaim.note(for: $0) } ?? "")
        return .canonical(
            ["id": item.id, "content": item.content, "pinned": item.pinned],
            text: "Запомнил #\(item.id)\(mark): \(item.content)\(replaced)\(note)"
        )
    }

    func memoryForget(_ args: [String: Any]) async throws -> ToolResult {
        guard let memory else { return .fail("Память недоступна") }
        guard let query = args["query"] as? String, !query.isEmpty else {
            return .fail("query обязателен")
        }
        let mode = (args["mode"] as? String)?.lowercased() ?? "forget"
        let previewOnly = Self.bool(args, "preview") ?? false
        do {
            let matches = try await memory.forgetPreview(
                query: query, force: true, visibility: memoryVisibility(args)
            )
            guard !matches.isEmpty else {
                return .ok("Ничего точного не найдено — ничего не удалено.")
            }
            var text = matches.map { "#\($0.id) [\($0.scope)] \($0.content)" }
                .joined(separator: "\n")
            if previewOnly {
                return .ok("Предпросмотр \(mode):\n\(text)\n"
                    + "История диалога, checkpoint и бэкапы не переписываются; "
                    + "tombstone заблокирует повторное извлечение.")
            }
            if mode == "avoid" {
                try await memory.avoid(ids: matches.map(\.id),
                                       reason: "пользователь: не использовать")
                return .ok("Помечено «не использовать», запись остаётся в истории:\n"
                    + text)
            }
            guard mode == "forget" else {
                return .fail("mode: forget | avoid")
            }
            let removed = try await memory.forget(
                query: query, force: true, visibility: memoryVisibility(args)
            )
            let ids = removed.map { "#\($0.id)" }.joined(separator: ", ")
            return .ok("Удалено из памяти: \(ids). Диалог, checkpoint и старые бэкапы "
                + "не переписаны; tombstone не даст факту вернуться при извлечении, "
                + "переиндексации и поддерживаемом восстановлении. Secure erase SSD/WAL "
                + "не обещается.")
        } catch {
            return .fail(error.localizedDescription)
        }
    }

    func memoryList(_ args: [String: Any]) async throws -> ToolResult {
        guard let memory else { return .fail("Память недоступна") }
        let items = try await memory.list(limit: 60, visibility: memoryVisibility(args))
        guard !items.isEmpty else { return .ok("Память пуста.") }
        let marks = MemoryContradiction.marks(items)
        return .ok(items.map { item in
            let mark = item.pinned ? "📌 " : ""
            let conflict = MemoryContradiction.suffix(item.id, marks: marks)
            let local = item.localOnly ? " [local-only]" : ""
            return "#\(item.id) \(mark)[\(item.kind)]\(local) \(item.content)\(conflict)"
        }.joined(separator: "\n"))
    }

    func memorySearch(_ args: [String: Any]) async throws -> ToolResult {
        guard let memory else { return .fail("Память недоступна") }
        let query = (args["query"] as? String)?
            .trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let visibility = memoryVisibility(args)

        if query.isEmpty {
            memoryUsage?.recordCall()
            let overview = try await memory.overview(visibility: visibility)
            memoryUsage?.recordHits(overview.count)
            let text = overview.isEmpty ? "Память пуста." : overview.map { item in
                let mark = item.pinned ? "📌 " : ""
                return "#\(item.id) \(mark)[\(item.kind)] \(item.content)"
            }.joined(separator: "\n")
            return Self.memoryHitsResult(query: "", items: overview, text: text)
        }

        memoryUsage?.recordCall()

        // R60: "as of" is a different question from "now".
        if let raw = args["at"] as? String, let date = CalendarDates.parse(raw) {
            let hits = try await memory.searchAt(query, at: date, visibility: visibility)
            memoryUsage?.recordHits(hits.count)
            guard !hits.isEmpty else {
                return Self.memoryHitsResult(query: query, items: [], text: "На эту дату ничего нет.")
            }
            let top = Array(hits.prefix(8))
            return Self.memoryHitsResult(
                query: query, items: top,
                text: "На \(String(raw.prefix(10))):\n"
                    + MemoryContradiction.groupedSearchText(top)
            )
        }

        if let id = Int64(query.hasPrefix("#") ? String(query.dropFirst()) : query),
           let item = try await memory.item(id: id) {
            let destination = try await memory.successor(of: id)
            let suffix = destination.map { " ⤶ #\($0)" }
                ?? (item.archived ? " [архив]" : "")
            return Self.memoryHitsResult(
                query: query, items: [item],
                text: "#\(item.id) [\(item.kind)] \(item.content)\(suffix)"
            )
        }

        if let embeddings {
            let search = HybridSearch(
                memory: memory, embeddings: embeddings, visibility: visibility,
                label: "memory_search",
                log: { line in ChatStore.logLatency(line) }
            )
            let outcome = await search.searchDetailed(query)
            let hits = outcome.hits
            memoryUsage?.recordHits(hits.count)
            if hits.isEmpty { await noteMiss(query) }
            guard !hits.isEmpty else {
                let reason = outcome.incomplete
                    ? " Поиск неполный: \(outcome.reason ?? "часть источников недоступна")."
                    : ""
                return Self.memoryHitsResult(
                    query: query, items: [], text: "Ничего не найдено." + reason
                )
            }
            let top = Array(hits.prefix(8).map(\.item))
            try? await memory.touch(
                ids: top.map(\.id), kind: .retrieved,
                requestID: currentUserMessageID.map(String.init)
            )
            return Self.memoryHitsResult(
                query: query, items: top,
                text: MemoryContradiction.groupedSearchText(top)
            )
        }

        let hits = try await memory.search(query, visibility: visibility)
        memoryUsage?.recordHits(hits.count)
        if hits.isEmpty { await noteMiss(query) }
        guard !hits.isEmpty else {
            return Self.memoryHitsResult(query: query, items: [], text: "Ничего не найдено.")
        }
        let top = Array(hits.prefix(8))
        try? await memory.touch(
            ids: top.map(\.id), kind: .retrieved,
            requestID: currentUserMessageID.map(String.init)
        )
        return Self.memoryHitsResult(
            query: query, items: top, text: MemoryContradiction.groupedSearchText(top)
        )
    }

    /// R73: read a range of an artifact by its source id. Another workspace/scope is
    /// refused; the model does not need the whole file to find a late paragraph.
    func artifactRead(_ args: [String: Any]) async throws -> ToolResult {
        guard let artifacts else { return .fail("Artifacts недоступны") }
        guard let id = args["id"] as? String, !id.isEmpty else {
            return .fail("id обязателен")
        }
        let offset = max(0, (args["offset"] as? Int) ?? 0)
        let limit = max(1, min((args["limit"] as? Int) ?? 8_000, 32_000))
        do {
            let result = try await artifacts.read(
                id: id, offset: offset, limit: limit,
                scope: "user", workspaceRoot: nil
            )
            var text = "artifact \(result.meta.id) \(result.meta.name) "
                + "\(result.meta.mime) с \(offset) до \(offset + limit) из \(result.meta.bytes)"
            if result.truncated { text += " (есть продолжение)" }
            text += "\n" + result.text
            return .ok(text)
        } catch {
            return .fail("Artifact недоступен: \(error.localizedDescription)")
        }
    }

    /// R63: search the persisted transcript, not the visible screen. Returns exact
    /// message ids, dates, snippets and a small neighbourhood; history can be
    /// incomplete only when the index says so.
    func historySearch(_ args: [String: Any]) async throws -> ToolResult {
        guard let history else { return .fail("История недоступна") }
        let query = (args["query"] as? String) ?? ""
        let from = (args["from"] as? String).flatMap(CalendarDates.parse)
        let to = (args["to"] as? String).flatMap(CalendarDates.parse)
        let role = (args["role"] as? String)?.lowercased()
        let project = (args["project"] as? String).map { resolve($0).path }
        let limit = max(1, min((args["limit"] as? Int) ?? 20, 50))
        do {
            let result = try await history.searchHistory(
                query: query, from: from, to: to, role: role,
                projectID: project, limit: limit
            )
            guard !result.hits.isEmpty else {
                return .ok("В истории ничего не найдено."
                    + (result.indexIncomplete
                        ? " Индекс истории не совпадает с базой." : ""))
            }
            var text = "История (вся база, не текущий экран):\n"
            for hit in result.hits {
                let date = String(hit.message.createdAt.prefix(16))
                let mark = hit.message.role == "user" ? "→" : "←"
                text += "#\(hit.message.id) \(date) \(mark) \(hit.snippet)"
                    + (hit.snippet.isEmpty ? hit.message.text.prefix(160) : "")
                    + "\n"
                if !hit.before.isEmpty || !hit.after.isEmpty {
                    let context = (hit.before.map(\.text) + hit.after.map(\.text))
                        .map { String($0.prefix(120)) }
                        .joined(separator: " / ")
                    text += "   рядом: \(context)\n"
                }
            }
            if result.indexIncomplete {
                text += "Индекс истории не совпадает с базой: часть обсуждений может "
                    + "отсутствовать в выдаче.\n"
            }
            return .ok(text)
        } catch {
            return .fail("Поиск по истории не удался: \(error.localizedDescription)")
        }
    }

    /// R61: explicit user feedback. It changes trust, never popularity; a correction
    /// replaces the wrong record through the normal supersede path.
    func memoryFeedback(_ args: [String: Any]) async throws -> ToolResult {
        guard let memory else { return .fail("Память недоступна") }
        guard let rawID = args["id"] as? Int64 ?? (args["id"] as? Int).map(Int64.init) else {
            return .fail("id обязателен")
        }
        guard let verdict = args["verdict"] as? String else {
            return .fail("verdict: correct | incorrect | stale")
        }
        do {
            let item = try await memory.feedback(
                id: rawID, verdict: verdict, correction: args["correction"] as? String
            )
            guard let item else { return .fail("Запись #\(rawID) не найдена.") }
            var text = "#\(item.id) [\(item.kind)] trust=\(item.trust): \(item.content)"
            if verdict == "incorrect", item.id != rawID {
                text += "\nПрежняя запись #\(rawID) заменена; популярность не менялась."
            }
            return .ok(text)
        } catch {
            return .fail(error.localizedDescription)
        }
    }

    /// D3: the value behind `memory_search` — ids and texts a caller can reuse without
    /// parsing the rendered block.
    static func memoryHitsResult(query: String, items: [MemoryItem], text: String) -> ToolResult {
        let hits: [[String: Any]] = items.map { item in
            ["id": item.id, "kind": item.kind, "content": item.content, "pinned": item.pinned]
        }
        return .canonical(
            ["query": query, "count": items.count, "hits": hits],
            text: text
        )
    }

    /// R32.4: an empty result over a non-empty memory is worth one log line.
    private func noteMiss(_ query: String) async {
        guard let memory else { return }
        let total = (try? await memory.count()) ?? 0
        if let line = MemoryMiss.line(query: query, hits: 0, total: total) {
            ChatStore.logLatency(line)
        }
    }

    /// R34.2: one read-only call that says whether memory is a tool or a dump.
    func memoryStats(_ args: [String: Any]) async throws -> ToolResult {
        guard let memory else { return .fail("Память недоступна") }
        let stats = try await memory.stats()
        guard stats.total > 0 || stats.archived > 0 else { return .ok("Память пуста.") }

        let areas = stats.byArea.sorted { $0.key < $1.key }
            .map { "\($0.key): \($0.value)" }
            .joined(separator: ", ")
        return .ok("""
        Всего: \(stats.total)
        Архивировано: \(stats.archived)
        По area: \(areas)
        Закреплено: \(stats.pinned)
        Не проверено (R33.1): \(stats.unverified)
        Противоречий (R33.3): \(stats.contradictions)
        Ни разу не читано: \(stats.neverUsed)
        Уйдёт под GC в ближайшие 30 дней: \(stats.gcSoon)
        """)
    }

// MARK: - Secrets
    func secretSave(_ args: [String: Any]) async throws -> ToolResult {
        guard let secrets else { return .fail("Секреты недоступны") }
        guard let alias = args["alias"] as? String, let value = args["value"] as? String else {
            return .fail("alias и value обязательны")
        }
        let item = try await secrets.save(alias: alias, value: value, note: args["note"] as? String)
        return .ok("Секрет сохранён: \(item.alias)")
    }

    func secretGet(_ args: [String: Any]) async throws -> ToolResult {
        guard let secrets else { return .fail("Секреты недоступны") }
        guard let alias = args["alias"] as? String else { return .fail("alias обязателен") }
        guard let item = try await secrets.get(alias: alias) else {
            return .fail("Секрет '\(alias)' не найден")
        }
        // Masked by default: the tool result becomes a tool message, then a stored
        // exchange, then part of the next request — so returning the value silently
        // hands the secret to the provider and keeps it in the transcript for good.
        guard Self.bool(args, "reveal") ?? false else {
            return .ok("\(item.alias) — значение скрыто (\(item.value.count) симв.). "
                + "Нужно на самом деле — повтори с reveal: true; значение уйдёт провайдеру.")
        }
        // The alias travels with the value: a revealed secret in the trace must be
        // identifiable as one at a glance.
        Self.auditReveal(alias: item.alias, workspace: workspace)
        return .ok("СЕКРЕТ \(item.alias): \(item.value)")
    }

    func secretSearch(_ args: [String: Any]) async throws -> ToolResult {
        guard let secrets else { return .fail("Секреты недоступны") }
        guard let query = args["query"] as? String else { return .fail("query обязателен") }
        let items = try await secrets.search(query)
        guard !items.isEmpty else { return .ok("Ничего не найдено.") }
        return .ok(items.map { "\($0.alias) — \($0.note ?? "")" }.joined(separator: "\n"))
    }
}
