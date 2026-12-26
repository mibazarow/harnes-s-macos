import Foundation
import GRDB

final class AppDatabase: Sendable {
    let queue: DatabaseQueue

    init(path: URL) throws {
        try AppPaths.ensureDirectory(path.deletingLastPathComponent())
        // R55: a staged restore is applied before any connection is opened. Replacing a
        // database under live connections is not safe, so the service stages it and the
        // next launch swaps it in one step.
        let restored = try Self.applyPendingRestoreIfNeeded(databasePath: path)

        var configuration = Configuration()
        // WAL: without it every write transaction creates and deletes a journal file.
        // The indexer writes thousands of small transactions per project, and this is
        // the difference between ~0.2 ms and ~0.01 ms per commit.
        configuration.journalMode = .wal
        configuration.busyMode = .timeout(5)
        configuration.prepareDatabase { db in
            try db.execute(sql: "PRAGMA foreign_keys = ON")
            try db.execute(sql: "PRAGMA synchronous = NORMAL")
        }

        let queue = try DatabaseQueue(path: path.path, configuration: configuration)
        // R54: the database holds plaintext secrets; the file must not be readable by
        // other local accounts even when the folder permissions are wider.
        try? FileManager.default.setAttributes([.posixPermissions: 0o600],
                                               ofItemAtPath: path.path)
        try Self.migrator.migrate(queue)
        if restored {
            // The restored file may carry an index from another schema state; rebuilding
            // is cheap compared to serving a search that silently misses records.
            try? queue.write { db in
                try db.execute(sql: "INSERT INTO memory_fts(memory_fts) VALUES('rebuild')")
            }
        }
        self.queue = queue
    }

    /// Returns true when a staged restore was swapped in.
    @discardableResult
    private static func applyPendingRestoreIfNeeded(databasePath: URL) throws -> Bool {
        let directory = databasePath.deletingLastPathComponent()
        let marker = directory.appendingPathComponent("restore-pending.json")
        guard FileManager.default.fileExists(atPath: marker.path) else { return false }
        let pending = try JSONDecoder().decode(
            PendingRestore.self, from: Data(contentsOf: marker)
        )
        let staging = URL(fileURLWithPath: pending.databaseStaging)
        guard staging.deletingLastPathComponent().standardizedFileURL
                == directory.standardizedFileURL,
              FileManager.default.fileExists(atPath: staging.path) else {
            throw ConfigurationError.invalidArguments(
                "Staging-файл восстановления отсутствует: \(pending.databaseStaging)."
            )
        }
        let manager = FileManager.default
        let replaced = directory.appendingPathComponent("harness.db.replaced")
        let config = directory.deletingLastPathComponent()
            .appendingPathComponent("config", isDirectory: true)
        let configStaging = pending.configStaging.map { URL(fileURLWithPath: $0) }
        let configReplaced = directory.deletingLastPathComponent()
            .appendingPathComponent("config.replaced", isDirectory: true)

        do {
            // Keep the file that is being replaced next to the database. The service also
            // wrote a VACUUM snapshot; this is a second, local recovery point.
            try? manager.removeItem(at: replaced)
            if manager.fileExists(atPath: databasePath.path) {
                try manager.moveItem(at: databasePath, to: replaced)
            }
            try? manager.removeItem(at: URL(fileURLWithPath: databasePath.path + "-wal"))
            try? manager.removeItem(at: URL(fileURLWithPath: databasePath.path + "-shm"))
            try manager.moveItem(at: staging, to: databasePath)
            try manager.setAttributes([.posixPermissions: 0o600],
                                      ofItemAtPath: databasePath.path)

            if let configStaging, manager.fileExists(atPath: configStaging.path) {
                try? manager.removeItem(at: configReplaced)
                if manager.fileExists(atPath: config.path) {
                    try manager.moveItem(at: config, to: configReplaced)
                }
                try manager.moveItem(at: configStaging, to: config)
            }
            try? manager.removeItem(at: marker)
            return true
        } catch {
            // Put the previous file back: a half-applied restore is worse than none.
            if !manager.fileExists(atPath: databasePath.path),
               manager.fileExists(atPath: replaced.path) {
                try? manager.moveItem(at: replaced, to: databasePath)
            }
            throw error
        }
    }

    init(inMemory: Bool = true) throws {
        var configuration = Configuration()
        configuration.prepareDatabase { db in
            try db.execute(sql: "PRAGMA foreign_keys = ON")
        }
        let queue = try DatabaseQueue(configuration: configuration)
        try Self.migrator.migrate(queue)
        self.queue = queue
    }

    private static var migrator: DatabaseMigrator {
        var migrator = DatabaseMigrator()

        migrator.registerMigration("v1") { db in
            try db.execute(sql: """
                CREATE TABLE providers (
                    id             TEXT PRIMARY KEY,
                    name           TEXT NOT NULL,
                    kind           TEXT NOT NULL DEFAULT 'openai_compatible',
                    base_url       TEXT NOT NULL,
                    auth_kind      TEXT NOT NULL DEFAULT 'bearer',
                    auth_header    TEXT,
                    api_key        TEXT,
                    models_json    TEXT,
                    default_model  TEXT,
                    cheap_model    TEXT,
                    embed_model    TEXT,
                    headers_json   TEXT,
                    context_window INTEGER NOT NULL DEFAULT 128000,
                    input_price    REAL,
                    output_price   REAL,
                    enabled        INTEGER NOT NULL DEFAULT 1,
                    is_default     INTEGER NOT NULL DEFAULT 0,
                    health         TEXT NOT NULL DEFAULT 'unknown',
                    last_check_at  TEXT,
                    created_at     TEXT NOT NULL,
                    updated_at     TEXT NOT NULL
                );

                CREATE UNIQUE INDEX idx_providers_default
                    ON providers(is_default) WHERE is_default = 1;

                CREATE TABLE secrets (
                    id         INTEGER PRIMARY KEY AUTOINCREMENT,
                    alias      TEXT NOT NULL COLLATE NOCASE UNIQUE,
                    value      TEXT NOT NULL,
                    note       TEXT,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );

                CREATE TABLE memory (
                    id             INTEGER PRIMARY KEY AUTOINCREMENT,
                    scope          TEXT NOT NULL DEFAULT 'user',
                    workspace_root TEXT,
                    content        TEXT NOT NULL,
                    kind           TEXT NOT NULL DEFAULT 'fact',
                    tags           TEXT NOT NULL DEFAULT '[]',
                    source         TEXT,
                    confidence     REAL NOT NULL DEFAULT 1.0,
                    created_at     TEXT NOT NULL,
                    updated_at     TEXT NOT NULL
                );

                CREATE VIRTUAL TABLE memory_fts USING fts5(
                    content,
                    content='memory',
                    content_rowid='id',
                    tokenize='unicode61 remove_diacritics 2'
                );

                CREATE TRIGGER memory_ai AFTER INSERT ON memory BEGIN
                    INSERT INTO memory_fts(rowid, content)
                    VALUES (new.id, new.content);
                END;

                CREATE TRIGGER memory_ad AFTER DELETE ON memory BEGIN
                    INSERT INTO memory_fts(memory_fts, rowid, content)
                    VALUES ('delete', old.id, old.content);
                END;

                CREATE TRIGGER memory_au AFTER UPDATE ON memory BEGIN
                    INSERT INTO memory_fts(memory_fts, rowid, content)
                    VALUES ('delete', old.id, old.content);
                    INSERT INTO memory_fts(rowid, content)
                    VALUES (new.id, new.content);
                END;

                CREATE TABLE embeddings (
                    ref_kind   TEXT NOT NULL,
                    ref_id     TEXT NOT NULL,
                    model      TEXT NOT NULL,
                    dim        INTEGER NOT NULL,
                    vector     BLOB NOT NULL,
                    text_hash  TEXT,
                    updated_at TEXT NOT NULL,
                    PRIMARY KEY (ref_kind, ref_id, model)
                );

                CREATE TABLE app_state (
                    key   TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                );
                """)
        }

        migrator.registerMigration("v2_reasoning_level") { db in
            if try !db.columns(in: "providers").contains(where: { $0.name == "reasoning_level" }) {
                try db.execute(sql: """
                    ALTER TABLE providers
                    ADD COLUMN reasoning_level TEXT NOT NULL DEFAULT 'off';
                    """)
            }
        }

        migrator.registerMigration("v3_embed_model") { db in
            if try !db.columns(in: "providers").contains(where: { $0.name == "embed_model" }) {
                try db.execute(sql: """
                    ALTER TABLE providers
                    ADD COLUMN embed_model TEXT;
                    """)
            }
        }

        migrator.registerMigration("v4_messages") { db in
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS messages (
                    id         INTEGER PRIMARY KEY AUTOINCREMENT,
                    role       TEXT NOT NULL,
                    text       TEXT NOT NULL,
                    reasoning  TEXT,
                    created_at TEXT NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_messages_created ON messages(created_at);
                """)
        }

        migrator.registerMigration("v5_memory_lifecycle") { db in
            let columns = try db.columns(in: "memory").map(\.name)
            if !columns.contains("pinned") {
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;")
            }
            if !columns.contains("hits") {
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN hits INTEGER NOT NULL DEFAULT 0;")
            }
            if !columns.contains("last_used_at") {
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN last_used_at TEXT;")
            }
        }

        migrator.registerMigration("v6_index_reuse") { db in
            let memoryColumns = try db.columns(in: "memory").map(\.name)
            if !memoryColumns.contains("content_hash") {
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN content_hash TEXT;")
            }
            try db.execute(sql: "CREATE INDEX IF NOT EXISTS idx_memory_hash ON memory(content_hash);")
            try db.execute(sql: "CREATE INDEX IF NOT EXISTS idx_memory_source ON memory(source);")

            // One row per indexed file: lets a re-index skip what did not change.
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS indexed_files (
                    path       TEXT PRIMARY KEY,
                    hash       TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );
                """)
        }

        migrator.registerMigration("v7_recovery_tables") { db in
            // These used to be created lazily inside FileSafetyService, on every write.
            // Schema lives in one place now.
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS file_versions (
                    id         INTEGER PRIMARY KEY AUTOINCREMENT,
                    path       TEXT NOT NULL,
                    stored_at  TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );
                """)
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS trash (
                    id            INTEGER PRIMARY KEY AUTOINCREMENT,
                    original_path TEXT NOT NULL,
                    stored_path   TEXT NOT NULL,
                    created_at    TEXT NOT NULL,
                    restored      INTEGER NOT NULL DEFAULT 0
                );
                """)
            try db.execute(sql: "CREATE INDEX IF NOT EXISTS idx_trash_restored ON trash(restored);")
        }

        migrator.registerMigration("v8_provider_temperature") { db in
            if try !db.columns(in: "providers").contains(where: { $0.name == "temperature" }) {
                try db.execute(sql: """
                    ALTER TABLE providers
                    ADD COLUMN temperature REAL NOT NULL DEFAULT 0.2;
                    """)
            }
        }

        migrator.registerMigration("v9_indexes_and_lazy_tables") { db in
            // The embedding cache is looked up by (kind, text hash) for every chunk on
            // every re-index. The primary key starts with ref_kind and cannot serve the
            // hash, so without this the lookup scans every vector of that kind.
            try db.execute(sql: """
                CREATE INDEX IF NOT EXISTS idx_embeddings_hash
                    ON embeddings(ref_kind, text_hash);
                """)

            // `file_versions` is queried by path on every `file_versions` tool call.
            try db.execute(sql: """
                CREATE INDEX IF NOT EXISTS idx_versions_path
                    ON file_versions(path, id DESC);
                """)

            // The system prompt is built on every turn with this exact ordering.
            try db.execute(sql: """
                CREATE INDEX IF NOT EXISTS idx_memory_pin_id
                    ON memory(pinned DESC, id ASC);
                """)

            // Every history query orders by id; nothing reads created_at.
            try db.execute(sql: "DROP INDEX IF EXISTS idx_messages_created;")

            // These two used to be created lazily inside write transactions, which put a
            // schema change on the hot path of every todo save.
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS schedules (
                    id               INTEGER PRIMARY KEY AUTOINCREMENT,
                    title            TEXT NOT NULL,
                    prompt           TEXT NOT NULL,
                    interval_minutes INTEGER NOT NULL,
                    last_run_at      TEXT,
                    next_run_at      TEXT NOT NULL,
                    enabled          INTEGER NOT NULL DEFAULT 1,
                    last_result      TEXT
                );
                """)
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS todos (
                    id         INTEGER PRIMARY KEY CHECK (id = 1),
                    payload    TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );
                """)
        }

        migrator.registerMigration("v10_message_exchanges") { db in
            // Tool calls and results live next to the message so a restart does not
            // erase what the agent already did. Without it the model starts over on
            // every launch, which looks like looping.
            if try !db.columns(in: "messages").contains(where: { $0.name == "exchanges" }) {
                try db.execute(sql: "ALTER TABLE messages ADD COLUMN exchanges TEXT;")
            }
        }

        migrator.registerMigration("v11_schedule_one_shot") { db in
            // A one-shot reminder needs an absolute firing time; interval_minutes alone
            // cannot express "tomorrow at 15:00".
            if try !db.columns(in: "schedules").contains(where: { $0.name == "fires_at" }) {
                try db.execute(sql: "ALTER TABLE schedules ADD COLUMN fires_at TEXT;")
            }
        }

        migrator.registerMigration("v12_embeddings_version") { db in
            // A counter the vector index watches to know when its resident matrix is
            // stale. A trigger keeps it honest for every writer — including raw deletes
            // in MemoryService — instead of trusting each service to invalidate.
            try db.execute(sql: """
                INSERT OR IGNORE INTO app_state (key, value) VALUES ('embeddings.version', '0');
                CREATE TRIGGER IF NOT EXISTS embeddings_version_insert
                AFTER INSERT ON embeddings BEGIN
                    UPDATE app_state SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT)
                    WHERE key = 'embeddings.version';
                END;
                CREATE TRIGGER IF NOT EXISTS embeddings_version_update
                AFTER UPDATE ON embeddings BEGIN
                    UPDATE app_state SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT)
                    WHERE key = 'embeddings.version';
                END;
                CREATE TRIGGER IF NOT EXISTS embeddings_version_delete
                AFTER DELETE ON embeddings BEGIN
                    UPDATE app_state SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT)
                    WHERE key = 'embeddings.version';
                END;
                """)
        }

        migrator.registerMigration("v13_memory_provenance") { db in
            // R30.2: memory grows only from the user's own words. `area` is a new axis
            // next to `kind`; `quote` keeps the verbatim fragment that authorized the
            // record, and `quote_verified` says the server checked it.
            let columns = try db.columns(in: "memory").map(\.name)
            if !columns.contains("area") {
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN area TEXT NOT NULL DEFAULT 'fact';")
            }
            if !columns.contains("quote") {
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN quote TEXT;")
            }
            if !columns.contains("quote_message_id") {
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN quote_message_id TEXT;")
            }
            if !columns.contains("quote_verified") {
                try db.execute(sql: """
                    ALTER TABLE memory ADD COLUMN quote_verified INTEGER NOT NULL DEFAULT 0;
                    """)
            }
            // Existing records were accepted by the person already: they are trusted
            // without a quote, and their area follows the old kind where it maps.
            try db.execute(sql: """
                UPDATE memory SET quote_verified = 1 WHERE quote_verified = 0;
                UPDATE memory SET area = 'preferences' WHERE kind IN ('preference', 'style');
                UPDATE memory SET area = 'people' WHERE kind IN ('person', 'people');
                UPDATE memory SET area = 'routines' WHERE kind IN ('routine', 'schedule');
                UPDATE memory SET area = 'lessons' WHERE kind IN ('lesson', 'correction');
                UPDATE memory SET area = 'decision' WHERE kind = 'decision';
                """)
        }

        migrator.registerMigration("v14_operations") { db in
            // R30.5: one row per mutating action, so a lost answer can never be repeated
            // silently. Only `unknown` blocks the retry.
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS operations (
                    id         INTEGER PRIMARY KEY AUTOINCREMENT,
                    tool       TEXT NOT NULL,
                    args_hash  TEXT NOT NULL,
                    claimed_at TEXT NOT NULL,
                    outcome    TEXT NOT NULL DEFAULT 'done'
                );
                CREATE INDEX IF NOT EXISTS operations_lookup
                    ON operations (tool, args_hash, claimed_at);
                """)
        }

        migrator.registerMigration("v15_actions") { db in
            // R30.6: the auditable trail. `because_*` answers "почему это было
            // разрешено"; tokens and cost make a monthly ceiling possible later.
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS actions (
                    id                INTEGER PRIMARY KEY AUTOINCREMENT,
                    session_id        TEXT NOT NULL,
                    message_id        TEXT NOT NULL,
                    step              INTEGER NOT NULL DEFAULT 0,
                    at                TEXT NOT NULL,
                    tool              TEXT NOT NULL,
                    args_summary      TEXT NOT NULL DEFAULT '',
                    outcome           TEXT NOT NULL DEFAULT 'done',
                    model             TEXT NOT NULL DEFAULT '',
                    prompt_tokens     INTEGER NOT NULL DEFAULT 0,
                    completion_tokens INTEGER NOT NULL DEFAULT 0,
                    cost_usd          REAL NOT NULL DEFAULT 0,
                    because_kind      TEXT NOT NULL DEFAULT 'message',
                    because_quote     TEXT NOT NULL DEFAULT ''
                );
                CREATE INDEX IF NOT EXISTS actions_at ON actions (at);
                """)
        }

        // An applied migration is never replayed — GRDB keeps a ledger — so the first
        // version of this one stays exactly as it shipped, or an old base and a fresh
        // one diverge. The rule it *should* have used lives in `v17_lesson_match`,
        // which runs on both.
        migrator.registerMigration("v16_lesson_area") { db in
            try db.execute(sql: """
                UPDATE memory SET area = 'lessons', kind = 'lesson'
                WHERE area = 'preferences'
                  AND (kind IN ('lesson', 'correction')
                       OR trim(content) LIKE 'не %'
                       OR trim(content) LIKE 'Не %'
                       OR trim(content) LIKE 'нельзя %'
                       OR trim(content) LIKE 'Нельзя %'
                       OR trim(content) LIKE 'никогда %'
                       OR trim(content) LIKE 'Никогда %')
                """)
        }

        migrator.registerMigration("v17_lesson_match") { db in
            // R30.8 follow-up: v16 matched only a sentence-initial «не», and every
            // correction in this base is phrased mid-sentence — «Миха не хочет…»,
            // «Миха запрещает…», «Миха работает только…». Match the prohibition
            // anywhere in the text instead and pick up what v16 missed.
            // `area = 'preferences'` bounds the move, so nothing filed as a fact or a
            // decision can be swallowed by the pattern.
            try db.execute(sql: """
                UPDATE memory SET area = 'lessons', kind = 'lesson'
                WHERE area = 'preferences'
                  AND (
                       kind IN ('lesson', 'correction')
                       OR lower(content) LIKE '% нельзя %'
                       OR lower(content) LIKE '% запрещ%'
                       OR lower(content) LIKE '% никогда %'
                       OR lower(content) LIKE '% не %'
                     )
                """)
        }

        migrator.registerMigration("v18_summary_boundary") { db in
            // M33: the checkpoint needs a high-water mark of messages it already covers.
            // New folds take only what comes after it and append to the existing text;
            // the old summary is never rebuilt. The pointer lives next to the checkpoint
            // rather than in the `messages` table because it is one value for the chat,
            // not a property of a message.
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS chat_state (
                    id              INTEGER PRIMARY KEY CHECK (id = 1),
                    summarized_up_to INTEGER NOT NULL DEFAULT 0,
                    updated_at      TEXT NOT NULL DEFAULT ''
                );
                INSERT OR IGNORE INTO chat_state (id, summarized_up_to, updated_at)
                VALUES (1, 0, '');
                """)
        }

        migrator.registerMigration("v19_memory_supersedes") { db in
            // R33.2: an outdated fact is replaced, not erased. The new row points at the
            // one it supersedes; the old row stays readable by id and drops out of the
            // prompt and of search.
            let columns = try db.columns(in: "memory").map(\.name)
            if !columns.contains("supersedes_id") {
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN supersedes_id INTEGER;")
            }
            try db.execute(sql: """
                CREATE INDEX IF NOT EXISTS idx_memory_supersedes
                    ON memory(supersedes_id);
                """)
        }

        migrator.registerMigration("v20_memory_importance") { db in
            // R33.3: garbage collection needs a signal that says "this record is
            // worthless". Default 1 means every existing record is kept: only a record
            // explicitly marked 0 can ever be collected, and only when untouched.
            let columns = try db.columns(in: "memory").map(\.name)
            if !columns.contains("importance") {
                try db.execute(sql: """
                    ALTER TABLE memory ADD COLUMN importance INTEGER NOT NULL DEFAULT 1;
                    """)
            }
            try db.execute(sql: """
                CREATE INDEX IF NOT EXISTS idx_memory_importance
                    ON memory(importance, last_used_at);
                """)
        }

        migrator.registerMigration("v21_memory_links") { db in
            // R33.1: memory is flat, so "this fact is about that person" had no place to
            // live. One row per edge; both directions are written by the service, so a
            // lookup never has to union two shapes.
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS memory_links (
                    from_id    INTEGER NOT NULL,
                    to_id      INTEGER NOT NULL,
                    relation   TEXT NOT NULL DEFAULT 'related',
                    created_at TEXT NOT NULL,
                    PRIMARY KEY (from_id, to_id)
                );
                CREATE INDEX IF NOT EXISTS idx_memory_links_to ON memory_links(to_id);
                """)
        }

        migrator.registerMigration("v22_summary_boundary_id") { db in
            // B1: `summarized_up_to` held a message *count* while everything reading it
            // treated it as a message *id*. The two drifted apart on restart, and the
            // boundary ran past the end of the history. The count moves to its own
            // column; the id is rebuilt from the count once, then maintained as an id.
            let columns = try db.columns(in: "chat_state").map(\.name)
            if !columns.contains("covered_message_count") {
                try db.execute(sql: """
                    ALTER TABLE chat_state
                    ADD COLUMN covered_message_count INTEGER NOT NULL DEFAULT 0;
                    """)
            }

            let legacy = try Int.fetchOne(
                db, sql: "SELECT summarized_up_to FROM chat_state WHERE id = 1"
            ) ?? 0
            let covered = try Int.fetchOne(
                db, sql: "SELECT covered_message_count FROM chat_state WHERE id = 1"
            ) ?? 0
            guard legacy > 0, covered == 0 else { return }

            try db.execute(
                sql: "UPDATE chat_state SET covered_message_count = ? WHERE id = 1",
                arguments: [legacy]
            )
            let boundary: Int
            if let id = try Int.fetchOne(
                db, sql: "SELECT id FROM messages ORDER BY id ASC LIMIT 1 OFFSET ?",
                arguments: [max(legacy - 1, 0)]
            ) {
                boundary = id
            } else {
                boundary = try Int.fetchOne(db, sql: "SELECT MAX(id) FROM messages") ?? 0
            }
            try db.execute(
                sql: "UPDATE chat_state SET summarized_up_to = ? WHERE id = 1",
                arguments: [boundary]
            )
        }

        migrator.registerMigration("v23_action_error") { db in
            // B8: `outcome = failed` said nothing about why. 44% of `memory_add` calls
            // ended that way and the reason was nowhere: not in the args, not in the log.
            let columns = try db.columns(in: "actions").map(\.name)
            if !columns.contains("error") {
                try db.execute(sql: "ALTER TABLE actions ADD COLUMN error TEXT;")
            }
        }

        migrator.registerMigration("v24_action_kind") { db in
            // B10: model calls were stored in `actions` under `tool = 'model'`, so every
            // "which tools do I use" query had the model at the top. The kind says what a
            // row is; the tool name stays whatever it is.
            let columns = try db.columns(in: "actions").map(\.name)
            if !columns.contains("kind") {
                try db.execute(sql: """
                    ALTER TABLE actions ADD COLUMN kind TEXT NOT NULL DEFAULT 'tool';
                    """)
            }
            try db.execute(sql: """
                UPDATE actions SET kind = 'model' WHERE tool = 'model' AND kind = 'tool';
                """)
        }

        migrator.registerMigration("v25_memory_merged") { db in
            try db.execute(sql: """
                ALTER TABLE memory ADD COLUMN merged_into INTEGER REFERENCES memory(id);
                ALTER TABLE memory ADD COLUMN archived INTEGER NOT NULL DEFAULT 0;
                CREATE INDEX memory_merged_into ON memory(merged_into);
                """)
        }

        migrator.registerMigration("v26_message_tools") { db in
            // Traces lived only in memory: after a restart the transcript showed the
            // tool calls as gone. Additive column; older rows stay NULL and are
            // rebuilt from `exchanges` on read.
            let columns = try db.columns(in: "messages").map(\.name)
            if !columns.contains("tools") {
                try db.execute(sql: "ALTER TABLE messages ADD COLUMN tools TEXT;")
            }
        }

        migrator.registerMigration("v27_provider_subagent_model") { db in
            // S5: additive. Existing rows get NULL, which means "as main".
            let columns = try db.columns(in: "providers").map(\.name)
            if !columns.contains("subagent_model") {
                try db.execute(sql: "ALTER TABLE providers ADD COLUMN subagent_model TEXT;")
            }
        }

        migrator.registerMigration("v28_operation_states") { db in
            // R67: prepared/running/succeeded/failed/unknown instead of a single
            // "done" written before the side effect. Old rows are marked legacy
            // (hash_version 0): their process-seeded hash cannot be reconstructed.
            let columns = try db.columns(in: "operations").map(\.name)
            if !columns.contains("state") {
                try db.execute(sql: "ALTER TABLE operations ADD COLUMN state TEXT NOT NULL DEFAULT 'legacy';")
                try db.execute(sql: "ALTER TABLE operations ADD COLUMN operation_id TEXT;")
                try db.execute(sql: "ALTER TABLE operations ADD COLUMN workspace TEXT;")
                try db.execute(sql: "ALTER TABLE operations ADD COLUMN target TEXT;")
                try db.execute(sql: "ALTER TABLE operations ADD COLUMN hash_version INTEGER NOT NULL DEFAULT 0;")
                try db.execute(sql: "ALTER TABLE operations ADD COLUMN finished_at TEXT;")
                try db.execute(sql: "ALTER TABLE operations ADD COLUMN note TEXT;")
                try db.execute(sql: """
                    UPDATE operations SET state = CASE outcome
                        WHEN 'unknown' THEN 'unknown'
                        WHEN 'failed' THEN 'failed'
                        ELSE 'legacy' END;
                    """)
            }
        }

        migrator.registerMigration("v29_memory_scope_index") { db in
            // R57: the default view filters personal plus the current project on every
            // read. Additive: no row is rewritten and legacy rows stay `scope=user`.
            try db.execute(sql: """
                CREATE INDEX IF NOT EXISTS memory_scope_root
                    ON memory (scope, workspace_root);
                """)
        }

        migrator.registerMigration("v30_message_identity") { db in
            // R78: a message has a client-side identity from creation, a logical
            // sequence independent of insert order, and a persisted status. Legacy rows
            // get a deterministic client id and `complete`, so old transcripts read as
            // before.
            let columns = try db.columns(in: "messages").map(\.name)
            if !columns.contains("client_id") {
                try db.execute(sql: "ALTER TABLE messages ADD COLUMN client_id TEXT;")
                try db.execute(sql: "ALTER TABLE messages ADD COLUMN run_id TEXT;")
                try db.execute(sql: "ALTER TABLE messages ADD COLUMN status TEXT NOT NULL DEFAULT 'complete';")
                try db.execute(sql: "ALTER TABLE messages ADD COLUMN sequence INTEGER;")
                try db.execute(sql: "ALTER TABLE messages ADD COLUMN updated_at TEXT;")
                try db.execute(sql: """
                    UPDATE messages SET client_id = 'legacy-' || id,
                        sequence = id, updated_at = created_at;
                    """)
                try db.execute(sql: """
                    CREATE UNIQUE INDEX IF NOT EXISTS messages_client_id
                        ON messages (client_id);
                    """)
            }
        }

        migrator.registerMigration("v31_grants") { db in
            // R69: permission comes from a person's decision, not from `confirm: true`
            // in the model's arguments. A grant is scoped and single-use.
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS grants (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    approval_id TEXT NOT NULL UNIQUE,
                    task_id TEXT,
                    tool TEXT NOT NULL,
                    action TEXT,
                    target TEXT,
                    workspace TEXT,
                    args_hash TEXT,
                    scope TEXT NOT NULL DEFAULT 'once',
                    source TEXT NOT NULL,
                    created_at TEXT NOT NULL,
                    expires_at TEXT NOT NULL,
                    used_at TEXT,
                    revoked_at TEXT
                );
                """)
            try db.execute(sql: """
                CREATE INDEX IF NOT EXISTS grants_task ON grants (task_id, revoked_at);
                """)
        }

        migrator.registerMigration("v32_memory_trust_events") { db in
            // R61: exposure and usefulness are different facts; trust is not priority.
            let columns = try db.columns(in: "memory").map(\.name)
            if !columns.contains("trust") {
                try db.execute(sql: """
                    ALTER TABLE memory ADD COLUMN trust TEXT NOT NULL DEFAULT 'unverified';
                    """)
                try db.execute(sql: """
                    UPDATE memory SET trust = CASE WHEN quote_verified = 1
                        THEN 'confirmed' ELSE 'unverified' END;
                    """)
            }
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS memory_events (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    memory_id INTEGER NOT NULL,
                    kind TEXT NOT NULL,
                    request_id TEXT,
                    at TEXT NOT NULL,
                    reason TEXT
                );
                """)
            try db.execute(sql: """
                CREATE INDEX IF NOT EXISTS memory_events_memory
                    ON memory_events (memory_id, kind, at);
                """)
        }

        migrator.registerMigration("v33_fact_provenance") { db in
            // R59: a fact points at the exact message and quote it came from. A found
            // quote is not the same claim as "the meaning is confirmed".
            let columns = try db.columns(in: "memory").map(\.name)
            if !columns.contains("source_client_id") {
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN source_client_id TEXT;")
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN quote_start INTEGER;")
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN quote_end INTEGER;")
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN quote_hash TEXT;")
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN subject TEXT;")
                try db.execute(sql: """
                    ALTER TABLE memory ADD COLUMN acquisition TEXT NOT NULL DEFAULT 'legacy';
                    """)
                try db.execute(sql: """
                    ALTER TABLE memory ADD COLUMN meaning_verified INTEGER NOT NULL DEFAULT 0;
                    """)
                try db.execute(sql: """
                    CREATE INDEX IF NOT EXISTS memory_source ON memory (source_client_id, quote_hash);
                    """)
            }
        }

        migrator.registerMigration("v34_extraction_jobs") { db in
            // R59: a failed extraction leaves repeatable work, not a silent gap.
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS extraction_jobs (
                    source_ids TEXT NOT NULL PRIMARY KEY,
                    error TEXT,
                    attempts INTEGER NOT NULL DEFAULT 0,
                    status TEXT NOT NULL DEFAULT 'pending',
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );
                """)
        }

        migrator.registerMigration("v35_history_search") { db in
            // R63: full read-only history search over the persisted transcript.
            let columns = try db.columns(in: "messages").map(\.name)
            if !columns.contains("project_id") {
                try db.execute(sql: "ALTER TABLE messages ADD COLUMN project_id TEXT;")
            }
            try db.execute(sql: """
                CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                    text, content = 'messages', content_rowid = 'id',
                    tokenize = 'unicode61 remove_diacritics 2'
                );
                """)
            try db.execute(sql: """
                CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts_vocab
                    USING fts5vocab(messages_fts, 'row');
                """)
            try db.execute(sql: """
                CREATE TRIGGER IF NOT EXISTS messages_fts_ai AFTER INSERT ON messages BEGIN
                    INSERT INTO messages_fts(rowid, text) VALUES (new.id, new.text);
                END;
                """)
            try db.execute(sql: """
                CREATE TRIGGER IF NOT EXISTS messages_fts_ad AFTER DELETE ON messages BEGIN
                    INSERT INTO messages_fts(messages_fts, rowid, text)
                    VALUES ('delete', old.id, old.text);
                END;
                """)
            try db.execute(sql: """
                CREATE TRIGGER IF NOT EXISTS messages_fts_au AFTER UPDATE OF text ON messages
                BEGIN
                    INSERT INTO messages_fts(messages_fts, rowid, text)
                    VALUES ('delete', old.id, old.text);
                    INSERT INTO messages_fts(rowid, text) VALUES (new.id, new.text);
                END;
                """)
            // Backfill is a single transaction; old rows become searchable immediately.
            try db.execute(sql: "INSERT INTO messages_fts(messages_fts) VALUES('rebuild')")
            try db.execute(sql: """
                CREATE INDEX IF NOT EXISTS messages_project ON messages (project_id, id);
                """)
        }

        migrator.registerMigration("v36_tombstones_local_only") { db in
            // R60: a deleted fact must not come back from a summary, a re-index or an
            // old backup. The tombstone stores hashes, not the deleted text.
            let columns = try db.columns(in: "memory").map(\.name)
            if !columns.contains("local_only") {
                try db.execute(sql: """
                    ALTER TABLE memory ADD COLUMN local_only INTEGER NOT NULL DEFAULT 0;
                    """)
            }
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS memory_tombstones (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    content_hash TEXT,
                    source_client_id TEXT,
                    quote_hash TEXT,
                    scope TEXT,
                    workspace_root TEXT,
                    reason TEXT,
                    created_at TEXT NOT NULL
                );
                """)
            try db.execute(sql: """
                CREATE INDEX IF NOT EXISTS memory_tombstones_hash
                    ON memory_tombstones (content_hash);
                """)
            try db.execute(sql: """
                CREATE INDEX IF NOT EXISTS memory_tombstones_source
                    ON memory_tombstones (source_client_id, quote_hash);
                """)
        }

        migrator.registerMigration("v37_memory_time_entities") { db in
            // R60: creation time is not the time the fact became true, and similarity
            // is not permission to rewrite meaning.
            let columns = try db.columns(in: "memory").map(\.name)
            if !columns.contains("observed_at") {
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN observed_at TEXT;")
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN valid_from TEXT;")
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN valid_to TEXT;")
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN claim_type TEXT NOT NULL DEFAULT 'fact';")
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN entity_id INTEGER;")
                try db.execute(sql: "UPDATE memory SET observed_at = created_at;")
            }
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS entities (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    canonical TEXT NOT NULL,
                    scope TEXT NOT NULL,
                    workspace_root TEXT,
                    created_at TEXT NOT NULL,
                    UNIQUE (canonical, scope, workspace_root)
                );
                """)
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS entity_aliases (
                    alias TEXT NOT NULL,
                    entity_id INTEGER NOT NULL,
                    PRIMARY KEY (alias, entity_id)
                );
                """)
            try db.execute(sql: """
                CREATE INDEX IF NOT EXISTS memory_entity ON memory (entity_id);
                """)
        }

        migrator.registerMigration("v38_memory_receipt") { db in
            // R74: which records were sent to the model, and why some were not.
            let columns = try db.columns(in: "messages").map(\.name)
            if !columns.contains("memory_receipt") {
                try db.execute(sql: "ALTER TABLE messages ADD COLUMN memory_receipt TEXT;")
            }
        }

        migrator.registerMigration("v39_provider_capabilities") { db in
            // R79: declared/manual/probed capabilities per endpoint+model.
            let columns = try db.columns(in: "providers").map(\.name)
            if !columns.contains("capabilities_json") {
                try db.execute(sql: "ALTER TABLE providers ADD COLUMN capabilities_json TEXT;")
            }
        }

        migrator.registerMigration("v40_tasks") { db in
            // R66: durable task card inside the chat, not a new session.
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS tasks (
                    id TEXT PRIMARY KEY,
                    goal TEXT NOT NULL,
                    constraints_json TEXT NOT NULL DEFAULT '[]',
                    workspace TEXT NOT NULL,
                    status TEXT NOT NULL,
                    last_step TEXT,
                    waiting_for TEXT,
                    next_step TEXT,
                    checkpoint TEXT,
                    run_id TEXT,
                    evidence TEXT,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );
                """)
        }

        migrator.registerMigration("v41_index_chunk_provenance") { db in
            // R71: a chunk knows its file range and ordinal, so an edit can be checked
            // against the result it came from.
            let columns = try db.columns(in: "memory").map(\.name)
            if !columns.contains("line_start") {
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN line_start INTEGER;")
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN line_end INTEGER;")
                try db.execute(sql: "ALTER TABLE memory ADD COLUMN chunk_ordinal INTEGER;")
            }
        }

        migrator.registerMigration("v42_artifacts") { db in
            // R73: attachments and large tool outputs are addressable sources, not a
            // prefix pasted into the prompt.
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS artifacts (
                    id TEXT PRIMARY KEY,
                    sha256 TEXT NOT NULL,
                    name TEXT NOT NULL,
                    mime TEXT NOT NULL,
                    bytes INTEGER NOT NULL,
                    scope TEXT NOT NULL,
                    workspace_root TEXT,
                    source TEXT NOT NULL,
                    stored_path TEXT NOT NULL,
                    created_at TEXT NOT NULL,
                    deleted_at TEXT
                );
                """)
            try db.execute(sql: "CREATE INDEX IF NOT EXISTS artifacts_hash ON artifacts (sha256);")
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS artifact_chunks (
                    artifact_id TEXT NOT NULL,
                    ordinal INTEGER NOT NULL,
                    page INTEGER,
                    start_offset INTEGER NOT NULL,
                    end_offset INTEGER NOT NULL,
                    text TEXT NOT NULL,
                    PRIMARY KEY (artifact_id, ordinal)
                );
                """)
            try db.execute(sql: """
                CREATE INDEX IF NOT EXISTS artifact_scope ON artifacts (scope, workspace_root);
                """)
        }

        migrator.registerMigration("v43_task_criteria") { db in
            // R68: completion is a list of checks with evidence, not the absence of tools.
            let columns = try db.columns(in: "tasks").map(\.name)
            if !columns.contains("criteria_json") {
                try db.execute(sql: """
                    ALTER TABLE tasks ADD COLUMN criteria_json TEXT NOT NULL DEFAULT '[]';
                    """)
            }
        }

        migrator.registerMigration("v44_schedule_occurrences") { db in
            // R76: a due time is a durable occurrence, not a callback that may be lost.
            let columns = try db.columns(in: "schedules").map(\.name)
            if !columns.contains("kind") {
                try db.execute(sql: "ALTER TABLE schedules ADD COLUMN kind TEXT NOT NULL DEFAULT 'action';")
                try db.execute(sql: "ALTER TABLE schedules ADD COLUMN workspace TEXT;")
                try db.execute(sql: "ALTER TABLE schedules ADD COLUMN missed_policy TEXT NOT NULL DEFAULT 'skip';")
            }
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS schedule_occurrences (
                    id TEXT PRIMARY KEY,
                    schedule_id INTEGER NOT NULL,
                    due_at TEXT NOT NULL,
                    status TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    title TEXT NOT NULL,
                    prompt TEXT NOT NULL,
                    workspace TEXT,
                    task_id TEXT,
                    result TEXT,
                    claimed_at TEXT,
                    finished_at TEXT,
                    UNIQUE (schedule_id, due_at)
                );
                """)
            try db.execute(sql: """
                CREATE INDEX IF NOT EXISTS occurrence_status
                    ON schedule_occurrences (status, due_at);
                """)
        }

        migrator.registerMigration("v45_knowledge_observations") { db in
            // R72: external knowledge is an observation with a source and a date, not a
            // user rule and not an eternal fact.
            try db.execute(sql: """
                CREATE TABLE IF NOT EXISTS knowledge_observations (
                    id TEXT PRIMARY KEY,
                    query TEXT,
                    kind TEXT NOT NULL,
                    statement TEXT NOT NULL,
                    url TEXT NOT NULL,
                    final_url TEXT,
                    title TEXT,
                    retrieved_at TEXT NOT NULL,
                    published_at TEXT,
                    quote TEXT,
                    text_hash TEXT NOT NULL,
                    scope TEXT NOT NULL,
                    workspace_root TEXT,
                    ttl_seconds INTEGER NOT NULL,
                    revision_of TEXT,
                    created_at TEXT NOT NULL
                );
                """)
            try db.execute(sql: """
                CREATE INDEX IF NOT EXISTS knowledge_url ON knowledge_observations (url, created_at);
                """)
        }

        return migrator

    }
}

enum Timestamps {
    static func now() -> String {
        Date().ISO8601Format()
    }
}
