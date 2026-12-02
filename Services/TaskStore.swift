import Foundation
import GRDB

/// R66: a task card inside one chat. It is not a user session and not a todo list; it
/// survives restart, remembers the last confirmed step and says what the work waits for.
struct TaskCard: Sendable, Equatable, Codable {
    enum Status: String, Codable, Sendable, CaseIterable {
        case queued, running, waiting, paused, partial, blocked, completed, failed, cancelled

        var isActive: Bool {
            [.queued, .running, .waiting, .paused, .partial, .blocked].contains(self)
        }
    }

    var id: String
    var goal: String
    var constraints: [String]
    var workspace: String
    var status: Status
    var lastConfirmedStep: String?
    var waitingFor: String?
    var nextStep: String?
    var checkpoint: String?
    var runID: String?
    var evidence: String?
    var criteria: [TaskCriterion] = []

    var summary: String {
        var lines = ["Цель: \(goal)", "Статус: \(status.rawValue)"]
        if !constraints.isEmpty { lines.append("Ограничения: " + constraints.joined(separator: "; ")) }
        if let lastConfirmedStep { lines.append("Последний шаг: \(lastConfirmedStep)") }
        if let waitingFor { lines.append("Ждёт: \(waitingFor)") }
        if let nextStep { lines.append("Дальше: \(nextStep)") }
        let unverified = criteria.filter { $0.required && $0.verifiedAt == nil }
        if !unverified.isEmpty {
            lines.append("Осталось проверить: " + unverified.map(\.description).joined(separator: ", "))
        }
        return lines.joined(separator: "\n")
    }
}

actor TaskStore {
    private let database: AppDatabase
    private static let allowed: [TaskCard.Status: Set<TaskCard.Status>] = [
        .queued: [.running, .cancelled, .paused],
        .running: [.waiting, .paused, .partial, .blocked, .completed, .failed, .cancelled],
        .waiting: [.running, .paused, .partial, .blocked, .cancelled, .failed],
        .paused: [.running, .partial, .blocked, .cancelled, .failed],
        .partial: [.running, .blocked, .cancelled, .failed, .completed],
        .blocked: [.running, .partial, .cancelled, .failed],
        .completed: [], .failed: [], .cancelled: []
    ]

    init(database: AppDatabase) {
        self.database = database
    }

    func current() throws -> TaskCard? {
        try database.queue.read { db in
            try Row.fetchOne(db, sql: """
                SELECT * FROM tasks ORDER BY updated_at DESC LIMIT 1
                """).map(Self.decode)
        }
    }

    /// A new goal either starts a new card or replaces the goal of the active one.
    @discardableResult
    func begin(goal: String, workspace: String, constraints: [String] = [],
               criteria: [TaskCriterion] = [], runID: String,
               continuation: Bool = false, now: Date = Date()) throws -> TaskCard {
        if let existing = try current(), existing.status.isActive {
            if continuation {
                var resumed = existing
                resumed.runID = runID
                resumed.status = .running
                resumed.waitingFor = nil
                resumed.checkpoint = existing.checkpoint ?? resumed.lastConfirmedStep
                if !criteria.isEmpty { resumed.criteria = criteria }
                try write(resumed, now: now)
                return resumed
            }
            var replaced = existing
            replaced.goal = goal
            replaced.workspace = workspace
            replaced.constraints = constraints
            replaced.status = .running
            replaced.runID = runID
            replaced.waitingFor = nil
            replaced.nextStep = nil
            replaced.evidence = nil
            replaced.criteria = criteria
            try write(replaced, now: now)
            return replaced
        }
        let card = TaskCard(
            id: UUID().uuidString, goal: goal, constraints: constraints,
            workspace: workspace, status: .running, lastConfirmedStep: nil,
            waitingFor: nil, nextStep: nil, checkpoint: nil, runID: runID,
            evidence: nil, criteria: criteria
        )
        try database.queue.write { db in
            try db.execute(sql: """
                INSERT INTO tasks (id, goal, constraints_json, workspace, status,
                    last_step, waiting_for, next_step, checkpoint, run_id, evidence,
                    criteria_json, created_at, updated_at)
                VALUES (?, ?, ?, ?, ?, NULL, NULL, NULL, NULL, ?, NULL, ?, ?, ?)
                """, arguments: [
                    card.id, card.goal, Self.encode(card.constraints), card.workspace,
                    card.status.rawValue, card.runID, Self.encodeCriteria(card.criteria),
                    now.ISO8601Format(), now.ISO8601Format()
                ])
        }
        return card
    }

    /// Only the current run may move the card. An old run that finishes late is ignored.
    func update(runID: String, status: TaskCard.Status? = nil,
                lastStep: String? = nil, waitingFor: String? = nil,
                nextStep: String? = nil, checkpoint: String? = nil,
                evidence: String? = nil, now: Date = Date()) throws -> TaskCard? {
        guard var card = try current(), card.status.isActive, card.runID == runID else {
            return nil
        }
        if let status, status != card.status {
            guard Self.allowed[card.status]?.contains(status) == true else { return card }
            card.status = status
        }
        if let lastStep { card.lastConfirmedStep = lastStep }
        if let waitingFor { card.waitingFor = waitingFor }
        if let nextStep { card.nextStep = nextStep }
        if let checkpoint { card.checkpoint = checkpoint }
        if let evidence { card.evidence = evidence }
        try write(card, now: now)
        return card
    }

    /// R68: a successful mutation proves the file state at that moment.
    func recordFileChange(runID: String, path: String, sha256: String,
                          now: Date = Date()) throws -> TaskCard? {
        guard var card = try current(), card.status.isActive, card.runID == runID else {
            return nil
        }
        if let index = card.criteria.firstIndex(where: {
            $0.kind == .fileChange && $0.description == "изменение файла"
        }) {
            card.criteria[index].evidence = "sha256:" + sha256 + "@" + path
            card.criteria[index].verifiedAt = now.ISO8601Format()
        } else if let index = card.criteria.firstIndex(where: {
            $0.kind == .fileChange && $0.description == path
        }) {
            card.criteria[index].evidence = "sha256:" + sha256
            card.criteria[index].verifiedAt = now.ISO8601Format()
        } else {
            card.criteria.append(TaskCriterion(
                id: UUID().uuidString, kind: .fileChange, description: path,
                required: true, evidence: "sha256:" + sha256,
                verifiedAt: now.ISO8601Format(), unavailable: false
            ))
        }
        // A mutation after a test makes that green test historical, not proof of the diff.
        for index in card.criteria.indices where card.criteria[index].kind == .test {
            card.criteria[index].verifiedAt = nil
            card.criteria[index].evidence = nil
        }
        try write(card, now: now)
        return card
    }

    @discardableResult
    func recordTest(runID: String, command: String, revision: String,
                    now: Date = Date()) throws -> TaskCard? {
        guard var card = try current(), card.status.isActive, card.runID == runID else {
            return nil
        }
        if let index = card.criteria.firstIndex(where: { $0.kind == .test }) {
            card.criteria[index].evidence = "test:" + revision + ":" + command
            card.criteria[index].verifiedAt = now.ISO8601Format()
        } else {
            card.criteria.append(TaskCriterion(
                id: UUID().uuidString, kind: .test, description: "тест: " + command,
                required: true, evidence: "test:" + revision + ":" + command,
                verifiedAt: now.ISO8601Format(), unavailable: false
            ))
        }
        try write(card, now: now)
        return card
    }

    /// R68: only evidence decides; a model or an answer cannot lower a criterion.
    func evaluate(runID: String, fileHashes: [String: String],
                  now: Date = Date()) throws -> TaskCard? {
        guard var card = try current(), card.status.isActive, card.runID == runID else {
            return nil
        }
        var remaining: [String] = []
        for index in card.criteria.indices where card.criteria[index].required {
            var criterion = card.criteria[index]
            if criterion.verifiedAt != nil, criterion.kind == .fileChange,
               criterion.description.hasPrefix("/"),
               let evidence = criterion.evidence,
               let expected = evidence.split(separator: ":").last.map(String.init) {
                let current = fileHashes[criterion.description]
                if current != expected {
                    criterion.verifiedAt = nil
                    criterion.evidence = nil
                }
            }
            card.criteria[index] = criterion
            if criterion.verifiedAt == nil { remaining.append(criterion.description) }
        }
        let required = card.criteria.filter(\.required)
        if required.isEmpty {
            card.status = .completed
            card.evidence = "ответ без изменения состояния"
        } else if remaining.isEmpty {
            card.status = .completed
            card.evidence = required.compactMap(\.evidence).joined(separator: "; ")
        } else {
            card.status = .partial
            card.waitingFor = "проверка: " + remaining.joined(separator: ", ")
            card.nextStep = "показать остаток: " + remaining.joined(separator: ", ")
        }
        try write(card, now: now)
        return card
    }

    /// R66: a question is not completion. It moves the card to waiting.
    func noteAnswer(question: Bool, runID: String, next: String? = nil,
                    now: Date = Date()) throws -> TaskCard? {
        if question {
            return try update(runID: runID, status: .waiting,
                               waitingFor: "ответ пользователя", nextStep: next, now: now)
        }
        return try update(runID: runID, now: now)
    }

    func pause(runID: String, now: Date = Date()) throws -> TaskCard? {
        try update(runID: runID, status: .paused, waitingFor: "нажали Stop", now: now)
    }

    func cancel(now: Date = Date()) throws {
        guard var card = try current(), card.status.isActive else { return }
        card.status = .cancelled
        try write(card, now: now)
    }

    func complete(runID: String, evidence: String, now: Date = Date()) throws -> TaskCard? {
        try update(runID: runID, status: .completed, evidence: evidence, now: now)
    }

    private func write(_ card: TaskCard, now: Date) throws {
        try database.queue.write { db in
            try db.execute(sql: """
                UPDATE tasks SET goal = ?, constraints_json = ?, workspace = ?, status = ?,
                    last_step = ?, waiting_for = ?, next_step = ?, checkpoint = ?,
                    run_id = ?, evidence = ?, criteria_json = ?, updated_at = ?
                WHERE id = ?
                """, arguments: [
                    card.goal, Self.encode(card.constraints), card.workspace,
                    card.status.rawValue, card.lastConfirmedStep, card.waitingFor,
                    card.nextStep, card.checkpoint, card.runID, card.evidence,
                    Self.encodeCriteria(card.criteria), now.ISO8601Format(), card.id
                ])
        }
    }

    static func decode(_ row: Row) -> TaskCard {
        TaskCard(
            id: row["id"], goal: row["goal"],
            constraints: decodeConstraints(row["constraints_json"]),
            workspace: row["workspace"],
            status: TaskCard.Status(rawValue: row["status"]) ?? .failed,
            lastConfirmedStep: row["last_step"], waitingFor: row["waiting_for"],
            nextStep: row["next_step"], checkpoint: row["checkpoint"],
            runID: row["run_id"], evidence: row["evidence"],
            criteria: decodeCriteria(row["criteria_json"])
        )
    }

    static func encode(_ values: [String]) -> String {
        String(data: (try? JSONEncoder().encode(values)) ?? Data("[]".utf8),
               encoding: .utf8) ?? "[]"
    }

    static func encodeCriteria(_ criteria: [TaskCriterion]) -> String {
        String(data: (try? JSONEncoder().encode(criteria)) ?? Data("[]".utf8),
               encoding: .utf8) ?? "[]"
    }

    static func decodeCriteria(_ raw: String?) -> [TaskCriterion] {
        guard let raw, let data = raw.data(using: .utf8) else { return [] }
        return (try? JSONDecoder().decode([TaskCriterion].self, from: data)) ?? []
    }

    static func decodeConstraints(_ raw: String?) -> [String] {
        guard let raw, let data = raw.data(using: .utf8) else { return [] }
        return (try? JSONDecoder().decode([String].self, from: data)) ?? []
    }
}
