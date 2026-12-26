import Foundation

/// R56: a compact, dialogue-free snapshot that can explain why search looks degraded:
/// index coverage, embedder presence, compaction boundary, backup status and cost
/// coverage. It never includes message text or prompt contents.
struct DiagnosticsReport: Codable, Sendable, Equatable {
    struct Index: Codable, Sendable, Equatable {
        var memoryActive: Int
        var ftsRows: Int
        var memoryVectors: Int
        var memoryMissingFromFTS: Int
        var workspaceChunks: Int
    }

    struct Compaction: Codable, Sendable, Equatable {
        var summarizedUpTo: Int
        var coveredCount: Int
        var summaryPresent: Bool
        var lockPresent: Bool
    }

    struct Usage: Codable, Sendable, Equatable {
        var requests: Int
        var unpricedRequests: Int
        var coverage: Double
        var cost: Double
        var estimatedCost: Double
        var dayCost: Double
        var dayRequests: Int
        var dailyBudget: Double?
        var dailyCalls: Int?
    }

    var generatedAt: String
    var appVersion: String
    var schemaVersion: Int
    var databaseBytes: Int
    var counts: [String: Int]
    var index: Index
    var embedderInstalled: Bool
    var compaction: Compaction
    var lastVerifiedBackup: String?
    var lastVerifiedBackupAt: String?
    var usage: Usage
    var extraction: String
}

enum Diagnostics {
    static func snapshot(services: AppServices, now: Date = Date()) async -> DiagnosticsReport {
        let counts = (try? await services.database.queue.read { db -> [String: Int] in
            let tables = try String.fetchAll(db, sql: """
                SELECT name FROM sqlite_master WHERE type = 'table'
                """)
            var result: [String: Int] = [:]
            for table in ["messages", "memory", "memory_fts", "embeddings", "operations",
                          "grants", "trash", "file_versions", "actions"] where tables.contains(table) {
                result[table] = try Int.fetchOne(db, sql: "SELECT COUNT(*) FROM \(table)") ?? 0
            }
            result["operations_unknown"] = tables.contains("operations")
                ? (try Int.fetchOne(db, sql: """
                    SELECT COUNT(*) FROM operations WHERE state = 'unknown'
                    """) ?? 0) : 0
            result["grants_active"] = tables.contains("grants")
                ? (try Int.fetchOne(db, sql: """
                    SELECT COUNT(*) FROM grants WHERE revoked_at IS NULL AND used_at IS NULL
                    """) ?? 0) : 0
            return result
        }) ?? [:]

        let active = (try? await services.database.queue.read { db -> Int in
            try Int.fetchOne(db, sql: """
                SELECT COUNT(*) FROM memory WHERE archived = 0 AND merged_into IS NULL
                  AND id NOT IN (
                    SELECT supersedes_id FROM memory WHERE supersedes_id IS NOT NULL
                  )
                """) ?? 0
        }) ?? 0
        let ftsRows = counts["memory_fts"] ?? 0
        let missing = (try? await services.database.queue.read { db -> Int in
            try Int.fetchOne(db, sql: """
                SELECT COUNT(*) FROM memory m WHERE m.archived = 0
                  AND NOT EXISTS (SELECT 1 FROM memory_fts f WHERE f.rowid = m.id)
                """) ?? 0
        }) ?? 0
        let vectors = (try? await services.database.queue.read { db -> Int in
            try Int.fetchOne(db, sql: """
                SELECT COUNT(*) FROM embeddings WHERE ref_kind = 'memory'
                """) ?? 0
        }) ?? 0
        let workspaceChunks = (try? await services.database.queue.read { db -> Int in
            try Int.fetchOne(db, sql: "SELECT COUNT(*) FROM memory WHERE kind = 'code'") ?? 0
        }) ?? 0

        let checkpoint = (try? await services.compaction.loadCheckpoint(database: services.database))
            ?? nil
        let boundary = (try? await services.compaction.loadSummarizedUpTo(database: services.database))
            ?? 0
        let lock = (try? await services.compaction.loadLock(database: services.database)) ?? nil

        let backups = (try? await services.backups.list()) ?? []
        let last = backups.first { $0.verified }
        let day = await services.usage.day(now)
        let totals = await services.usage.totals()
        let budget = await services.usage.budget()

        let bytes = (try? FileManager.default.attributesOfItem(
            atPath: AppPaths.databaseURL.path
        ))?[.size] as? NSNumber

        return DiagnosticsReport(
            generatedAt: now.ISO8601Format(),
            appVersion: BackupService.appVersion,
            schemaVersion: (try? await services.database.queue.read { db in
                try Int.fetchOne(db, sql: "SELECT COUNT(*) FROM grdb_migrations") ?? 0
            }) ?? 0,
            databaseBytes: bytes?.intValue ?? 0,
            counts: counts,
            index: DiagnosticsReport.Index(
                memoryActive: active, ftsRows: ftsRows, memoryVectors: vectors,
                memoryMissingFromFTS: missing, workspaceChunks: workspaceChunks
            ),
            embedderInstalled: FileManager.default.fileExists(
                atPath: AppPaths.embeddingModelDirectory.path
            ),
            compaction: DiagnosticsReport.Compaction(
                summarizedUpTo: boundary,
                coveredCount: checkpoint?.coveredMessageCount ?? 0,
                summaryPresent: !(checkpoint?.summary.isEmpty ?? true),
                lockPresent: lock != nil
            ),
            lastVerifiedBackup: last?.id,
            lastVerifiedBackupAt: last?.createdAt,
            usage: DiagnosticsReport.Usage(
                requests: totals.requests,
                unpricedRequests: totals.unpricedRequests,
                coverage: await services.usage.coverage(totals),
                cost: totals.cost,
                estimatedCost: totals.estimatedCost,
                dayCost: day.cost + day.estimatedCost,
                dayRequests: day.requests,
                dailyBudget: budget.dailyCost,
                dailyCalls: budget.dailyCalls
            ),
            extraction: "not-recorded"
        )
    }

    /// Writes JSON to artifacts. No message text, prompts, quotes or secrets.
    static func export(
        _ report: DiagnosticsReport,
        directory: URL = AppPaths.artifactsDirectory,
        now: Date = Date()
    ) throws -> URL {
        try AppPaths.ensureDirectory(directory)
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        let url = directory.appendingPathComponent(
            "diagnostics-\(Int(now.timeIntervalSince1970)).json"
        )
        try encoder.encode(report).write(to: url, options: [.atomic])
        try FileManager.default.setAttributes([.posixPermissions: 0o600],
                                              ofItemAtPath: url.path)
        return url
    }
}
