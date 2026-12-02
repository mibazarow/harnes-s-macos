import Foundation
import GRDB

/// R59: one row per failed extraction range. A source message is never lost: the job
/// stores only stable client ids, not a second copy of the text.
actor ExtractionJobs {
    struct Job: Sendable, Equatable {
        let sourceIDs: [String]
        let error: String?
        let attempts: Int
    }

    static let maxAttempts = 3
    private let database: AppDatabase

    init(database: AppDatabase) {
        self.database = database
    }

    func enqueue(sourceIDs: [String], error: String?, now: Date = Date()) throws {
        let unique = Array(Set(sourceIDs.filter { !$0.isEmpty })).sorted()
        guard !unique.isEmpty else { return }
        guard let data = try? JSONEncoder().encode(unique),
              let raw = String(data: data, encoding: .utf8) else { return }
        try database.queue.write { db in
            try db.execute(sql: """
                INSERT INTO extraction_jobs (source_ids, error, attempts, status,
                    created_at, updated_at)
                VALUES (?, ?, 0, 'pending', ?, ?)
                ON CONFLICT(source_ids) DO UPDATE SET
                    error = excluded.error, updated_at = excluded.updated_at
                """, arguments: [raw, error, now.ISO8601Format(), now.ISO8601Format()])
        }
    }

    func pending(limit: Int = 5) throws -> [Job] {
        try database.queue.read { db in
            try Row.fetchAll(db, sql: """
                SELECT source_ids, error, attempts FROM extraction_jobs
                WHERE status = 'pending' ORDER BY updated_at ASC LIMIT \(limit)
                """).compactMap { row -> Job? in
                guard let raw: String = row["source_ids"],
                      let data = raw.data(using: .utf8),
                      let ids = try? JSONDecoder().decode([String].self, from: data) else {
                    return nil
                }
                return Job(sourceIDs: ids, error: row["error"], attempts: row["attempts"])
            }
        }
    }

    func complete(_ job: Job, now: Date = Date()) throws {
        try database.queue.write { db in
            try db.execute(sql: """
                UPDATE extraction_jobs SET status = 'done', updated_at = ?
                WHERE source_ids = ?
                """, arguments: [now.ISO8601Format(), Self.encode(job.sourceIDs)])
        }
    }

    func fail(_ job: Job, error: String, now: Date = Date()) throws {
        let attempts = job.attempts + 1
        let status = attempts >= Self.maxAttempts ? "abandoned" : "pending"
        try database.queue.write { db in
            try db.execute(sql: """
                UPDATE extraction_jobs SET attempts = ?, status = ?, error = ?, updated_at = ?
                WHERE source_ids = ?
                """, arguments: [attempts, status, error, now.ISO8601Format(),
                                 Self.encode(job.sourceIDs)])
        }
    }

    private static func encode(_ ids: [String]) -> String {
        guard let data = try? JSONEncoder().encode(ids),
              let raw = String(data: data, encoding: .utf8) else { return "[]" }
        return raw
    }
}

/// R59: bounded retry of failed extraction jobs, using the original messages. Missing
/// sources are abandoned: a deleted conversation must not be resurrected.
enum ExtractionRetry {
    @discardableResult
    static func run(
        services: AppServices,
        provider: ProviderModel,
        model: String
    ) async -> Int {
        let jobs = (try? await services.extractionJobs.pending()) ?? []
        var recovered = 0
        for job in jobs {
            var messages: [ContextMessage] = []
            var ids: [Int: String] = [:]
            var missing = false
            for (index, clientID) in job.sourceIDs.enumerated() {
                guard let stored = try? await services.history.message(clientID: clientID),
                      stored.role == "user" else {
                    missing = true
                    continue
                }
                messages.append(ContextMessage(id: index, role: "user", text: stored.text))
                ids[index] = stored.clientID ?? clientID
            }
            if messages.isEmpty || missing {
                // Cancelled/deleted sources are not processed.
                try? await services.extractionJobs.complete(job)
                continue
            }
            do {
                let candidates = try await FactExtractor().extract(
                    messages: messages, sourceIDs: ids, provider: provider, model: model,
                    usage: services.usage
                )
                _ = await MemoryFactWriter().write(
                    candidates, memory: services.memory, embeddings: services.embeddings
                )
                try await services.extractionJobs.complete(job)
                recovered += 1
            } catch {
                try? await services.extractionJobs.fail(
                    job, error: error.localizedDescription
                )
            }
        }
        return recovered
    }
}
