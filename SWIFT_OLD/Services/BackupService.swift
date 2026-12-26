import Foundation
import GRDB

/// R55: a backup is a verified snapshot with a manifest, not "the .db file happened to
/// be copied". Creation and restore both go through SQLite, never through a file copy
/// of a live WAL database.
struct BackupManifest: Codable, Sendable, Equatable {
    var id: String
    var createdAt: String
    var appVersion: String
    var schemaVersion: Int
    var databaseBytes: Int
    var counts: [String: Int]
    var files: [String]
    var verified: Bool
    var note: String?
}

struct BackupRecord: Sendable, Equatable {
    let id: String
    let directory: URL
    let createdAt: String
    let databaseBytes: Int
    let verified: Bool
    let legacy: Bool
    let note: String?
}

/// A pending restore is applied by `AppDatabase` before it opens the file: replacing a
/// database under live connections is not safe, so the app stages and asks for a restart.
struct PendingRestore: Codable, Sendable {
    var id: String
    var databaseStaging: String
    var configStaging: String?
    var preRestoreDatabase: String?
    var preRestoreConfig: String?
}

actor BackupService {
    private let database: AppDatabase
    private let backupsDirectory: URL
    private let databasePath: URL
    private let configDirectory: URL
    private let legacyDirectory: URL
    private let fileManager = FileManager.default

    init(
        database: AppDatabase,
        backupsDirectory: URL = AppPaths.backupsDirectory,
        databasePath: URL = AppPaths.databaseURL,
        configDirectory: URL = AppPaths.configDirectory,
        legacyDirectory: URL = AppPaths.dataDirectory.appendingPathComponent("backup")
    ) {
        self.database = database
        self.backupsDirectory = backupsDirectory
        self.databasePath = databasePath
        self.configDirectory = configDirectory
        self.legacyDirectory = legacyDirectory
    }

    static func schemaVersion(at path: URL) throws -> Int {
        let queue = try DatabaseQueue(path: path.path)
        return try queue.read { db in
            try Int.fetchOne(db, sql: "SELECT COUNT(*) FROM grdb_migrations") ?? 0
        }
    }

    static func currentSchemaVersion(database: AppDatabase) throws -> Int {
        try database.queue.read { db in
            try Int.fetchOne(db, sql: "SELECT COUNT(*) FROM grdb_migrations") ?? 0
        }
    }

    @discardableResult
    func create(note: String? = nil, now: Date = Date()) throws -> BackupManifest {
        try AppPaths.ensureDirectory(backupsDirectory)
        try fileManager.setAttributes([.posixPermissions: 0o700],
                                      ofItemAtPath: backupsDirectory.path)
        let id = "backup-\(Int(now.timeIntervalSince1970))-\(UUID().uuidString.prefix(8))"
        let directory = backupsDirectory.appendingPathComponent(id, isDirectory: true)
        try AppPaths.ensureDirectory(directory)
        do {
            let dbCopy = directory.appendingPathComponent("harness.db")
            try database.queue.writeWithoutTransaction { db in
                try db.execute(sql: "VACUUM INTO ?", arguments: [dbCopy.path])
            }
            try fileManager.setAttributes([.posixPermissions: 0o600],
                                          ofItemAtPath: dbCopy.path)

            let verification = try Self.inspect(databaseAt: dbCopy)
            guard verification.schemaVersion <= (try Self.currentSchemaVersion(database: database))
            else {
                throw ConfigurationError.invalidArguments(
                    "Копия новее текущей схемы — восстановление несовместимо."
                )
            }

            var files = ["harness.db"]
            let configCopy = directory.appendingPathComponent("config", isDirectory: true)
            if fileManager.fileExists(atPath: configDirectory.path) {
                try fileManager.copyItem(at: configDirectory, to: configCopy)
                files.append("config")
            }

            var manifest = BackupManifest(
                id: id,
                createdAt: now.ISO8601Format(),
                appVersion: Self.appVersion,
                schemaVersion: verification.schemaVersion,
                databaseBytes: verification.bytes,
                counts: verification.counts,
                files: files,
                verified: true,
                note: note
            )
            manifest.verified = true
            try Self.writeManifest(manifest, to: directory)
            return manifest
        } catch {
            try? fileManager.removeItem(at: directory)
            throw error
        }
    }

    /// Re-runs integrity and schema checks on the copy and updates the manifest's status.
    @discardableResult
    func verify(_ id: String) throws -> BackupManifest {
        let directory = backupsDirectory.appendingPathComponent(id, isDirectory: true)
        guard var manifest = Self.readManifest(in: directory) else {
            throw ConfigurationError.notFound("манифест \(id)")
        }
        let dbCopy = directory.appendingPathComponent("harness.db")
        guard fileManager.fileExists(atPath: dbCopy.path) else {
            throw ConfigurationError.notFound("\(id)/harness.db")
        }
        do {
            let verification = try Self.inspect(databaseAt: dbCopy)
            guard verification.schemaVersion <= (try Self.currentSchemaVersion(database: database))
            else {
                throw ConfigurationError.invalidArguments("Копия новее текущей схемы.")
            }
            for file in manifest.files where file != "harness.db" {
                guard fileManager.fileExists(
                    atPath: directory.appendingPathComponent(file).path
                ) else {
                    throw ConfigurationError.notFound("\(id)/\(file)")
                }
            }
            manifest.verified = true
            manifest.counts = verification.counts
            manifest.databaseBytes = verification.bytes
            manifest.schemaVersion = verification.schemaVersion
            try Self.writeManifest(manifest, to: directory)
            return manifest
        } catch {
            // R55: a copy that failed verification must not keep saying "verified".
            manifest.verified = false
            try? Self.writeManifest(manifest, to: directory)
            throw error
        }
    }

    /// R60: deleting an old backup is a separate destructive decision, never a side
    /// effect of "forget".
    func delete(_ id: String, confirmed: Bool) throws {
        guard confirmed else {
            throw ConfigurationError.invalidArguments(
                "Удаление бэкапа требует отдельного подтверждения."
            )
        }
        let record = try list().first { $0.id == id }
        guard let record else { throw ConfigurationError.notFound("бэкап \(id)") }
        try fileManager.removeItem(at: record.directory)
    }

    func list() throws -> [BackupRecord] {
        var records: [BackupRecord] = []
        if let names = try? fileManager.contentsOfDirectory(atPath: backupsDirectory.path) {
            for name in names {
                let directory = backupsDirectory.appendingPathComponent(name, isDirectory: true)
                guard let manifest = Self.readManifest(in: directory) else { continue }
                records.append(BackupRecord(
                    id: manifest.id, directory: directory, createdAt: manifest.createdAt,
                    databaseBytes: manifest.databaseBytes, verified: manifest.verified,
                    legacy: false, note: manifest.note
                ))
            }
        }
        // R55: merge snapshots and pre-restore copies are bare .db files in the same
        // folder. They are useful, but without a manifest they are not "verified".
        if let names = try? fileManager.contentsOfDirectory(atPath: backupsDirectory.path) {
            for name in names where name.hasSuffix(".db") {
                let url = backupsDirectory.appendingPathComponent(name)
                let size = (try? fileManager.attributesOfItem(atPath: url.path))?[.size]
                    as? NSNumber
                records.append(BackupRecord(
                    id: name, directory: url, createdAt: "", databaseBytes: size?.intValue ?? 0,
                    verified: false, legacy: true, note: "снимок без манифеста"
                ))
            }
        }
        // The old singular `backup` folder stays readable as well.
        if let names = try? fileManager.contentsOfDirectory(atPath: legacyDirectory.path) {
            for name in names where name.hasSuffix(".db") {
                let url = legacyDirectory.appendingPathComponent(name)
                let size = (try? fileManager.attributesOfItem(atPath: url.path))?[.size]
                    as? NSNumber
                records.append(BackupRecord(
                    id: name, directory: url, createdAt: "", databaseBytes: size?.intValue ?? 0,
                    verified: false, legacy: true, note: "старая копия без манифеста"
                ))
            }
        }
        return records.sorted { $0.createdAt > $1.createdAt }
    }

    /// Stages a restore and asks for a restart. `writersStopped` is the caller's promise
    /// that chat, indexing and compaction are not writing.
    func restore(
        _ id: String, dryRun: Bool = false, writersStopped: Bool = false, now: Date = Date()
    ) throws -> String {
        guard writersStopped else {
            throw ConfigurationError.invalidArguments(
                "Восстановление требует остановленных писателей: останови ход, индексацию и компакцию."
            )
        }
        let record = try list().first { $0.id == id && !$0.legacy }
        guard let record else { throw ConfigurationError.notFound("бэкап \(id)") }
        var manifest = try verify(id)
        guard !manifest.files.isEmpty else {
            throw ConfigurationError.invalidArguments("В бэкапе нет файлов.")
        }
        let sourceDB = record.directory.appendingPathComponent("harness.db")
        let inspection = try Self.inspect(databaseAt: sourceDB)
        guard inspection.schemaVersion <= (try Self.currentSchemaVersion(database: database))
        else {
            throw ConfigurationError.invalidArguments(
                "Версия бэкапа \(inspection.schemaVersion) новее текущей — обнови приложение."
            )
        }
        let summary = "Бэкап \(id): \(inspection.counts), \(inspection.bytes) байт, "
            + "схема \(inspection.schemaVersion)."
        guard !dryRun else { return summary + " Dry-run: ничего не изменено." }

        let databaseDirectory = databasePath.deletingLastPathComponent()
        let stagingDB = databaseDirectory.appendingPathComponent("harness.db.staging")
        let stagingConfig = databaseDirectory.deletingLastPathComponent()
            .appendingPathComponent("config.staging")
        let marker = databaseDirectory.appendingPathComponent("restore-pending.json")
        do {
            try? fileManager.removeItem(at: stagingDB)
            try fileManager.copyItem(at: sourceDB, to: stagingDB)
            try fileManager.setAttributes([.posixPermissions: 0o600],
                                          ofItemAtPath: stagingDB.path)

            var configSource: URL?
            if manifest.files.contains("config") {
                let source = record.directory.appendingPathComponent("config", isDirectory: true)
                guard fileManager.fileExists(atPath: source.path) else {
                    throw ConfigurationError.notFound("\(id)/config")
                }
                try? fileManager.removeItem(at: stagingConfig)
                try fileManager.copyItem(at: source, to: stagingConfig)
                configSource = stagingConfig
            }

            // Preserve what is about to be replaced, using a consistent snapshot rather
            // than a raw copy of a live WAL file.
            try AppPaths.ensureDirectory(backupsDirectory)
            let preRestore = backupsDirectory.appendingPathComponent(
                "pre-restore-\(Int(now.timeIntervalSince1970)).db"
            )
            try database.queue.writeWithoutTransaction { db in
                try db.execute(sql: "VACUUM INTO ?", arguments: [preRestore.path])
            }
            try fileManager.setAttributes([.posixPermissions: 0o600],
                                          ofItemAtPath: preRestore.path)

            var pending = PendingRestore(
                id: id, databaseStaging: stagingDB.path,
                configStaging: configSource?.path,
                preRestoreDatabase: preRestore.path, preRestoreConfig: nil
            )
            if configSource != nil {
                let configBackup = backupsDirectory.appendingPathComponent(
                    "pre-restore-config-\(Int(now.timeIntervalSince1970))",
                    isDirectory: true
                )
                if fileManager.fileExists(atPath: configDirectory.path) {
                    try fileManager.copyItem(at: configDirectory, to: configBackup)
                }
                pending.preRestoreConfig = configBackup.path
            }
            let data = try JSONEncoder().encode(pending)
            try data.write(to: marker, options: [.atomic])
            try fileManager.setAttributes([.posixPermissions: 0o600],
                                          ofItemAtPath: marker.path)
            return summary + " Готово к перезапуску: база заменится при следующем старте."
        } catch {
            try? fileManager.removeItem(at: stagingDB)
            try? fileManager.removeItem(at: stagingConfig)
            try? fileManager.removeItem(at: marker)
            throw error
        }
    }

    // MARK: - inspection

    private struct Inspection {
        let schemaVersion: Int
        let bytes: Int
        let counts: [String: Int]
    }

    private static func inspect(databaseAt url: URL) throws -> Inspection {
        let queue = try DatabaseQueue(path: url.path)
        // FTS5's `integrity-check` is a special INSERT: it passes in a read-write
        // connection but SQLite rejects it inside GRDB's read-only transaction.
        try queue.write { db in
            let tables = try String.fetchAll(db, sql: """
                SELECT name FROM sqlite_master WHERE type = 'table'
                """)
            guard tables.contains("messages"), tables.contains("memory") else {
                throw ConfigurationError.invalidArguments(
                    "В копии нет таблиц истории или памяти."
                )
            }
            if tables.contains("memory_fts") {
                do {
                    try db.execute(sql: """
                        INSERT INTO memory_fts(memory_fts) VALUES('integrity-check')
                        """)
                } catch {
                    throw ConfigurationError.invalidArguments(
                        "Индекс памяти в копии не совпадает с содержимым: "
                            + error.localizedDescription
                    )
                }
            }
        }
        defer {
            try? FileManager.default.removeItem(at: URL(fileURLWithPath: url.path + "-wal"))
            try? FileManager.default.removeItem(at: URL(fileURLWithPath: url.path + "-shm"))
        }
        return try queue.read { db in
            guard let integrity = try String.fetchOne(db, sql: "PRAGMA integrity_check"),
                  integrity == "ok" else {
                throw ConfigurationError.invalidArguments(
                    "Копия повреждена: PRAGMA integrity_check не вернул ok."
                )
            }
            let tables = try String.fetchAll(db, sql: """
                SELECT name FROM sqlite_master WHERE type = 'table'
                """)
            var counts: [String: Int] = [:]
            for table in ["messages", "memory", "providers", "operations", "grants",
                          "file_versions", "todos", "schedules"] where tables.contains(table) {
                counts[table] = try Int.fetchOne(
                    db, sql: "SELECT COUNT(*) FROM \(table)"
                ) ?? 0
            }
            if tables.contains("memory_fts") {
                counts["memory_fts"] = try Int.fetchOne(
                    db, sql: "SELECT COUNT(*) FROM memory_fts"
                ) ?? 0
            }
            let bytes = (try FileManager.default.attributesOfItem(atPath: url.path))[.size]
                as? NSNumber
            return Inspection(
                schemaVersion: try Int.fetchOne(
                    db, sql: "SELECT COUNT(*) FROM grdb_migrations"
                ) ?? 0,
                bytes: bytes?.intValue ?? 0,
                counts: counts
            )
        }
    }

    private static func readManifest(in directory: URL) -> BackupManifest? {
        let url = directory.appendingPathComponent("manifest.json")
        guard let data = try? Data(contentsOf: url) else { return nil }
        return try? JSONDecoder().decode(BackupManifest.self, from: data)
    }

    private static func writeManifest(_ manifest: BackupManifest, to directory: URL) throws {
        let url = directory.appendingPathComponent("manifest.json")
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        try encoder.encode(manifest).write(to: url, options: [.atomic])
        try FileManager.default.setAttributes([.posixPermissions: 0o600],
                                              ofItemAtPath: url.path)
    }

    static var appVersion: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String
            ?? "dev"
    }
}
