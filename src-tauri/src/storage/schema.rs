//! Schema and migrations v1..v49, ported from `Storage/AppDatabase.swift`.
//!
//! The SQL text is kept byte-compatible with GRDB: SQLite stores the original
//! CREATE statements in `sqlite_master`, and the Swift app must keep opening a
//! database created here without running its own migrations again. The ledger
//! table `grdb_migrations` is therefore created and filled with the same ids.

use rusqlite::{Connection, OptionalExtension, Result, Transaction};

pub const MIGRATIONS: &[&str] = &[
    "v1",
    "v2_reasoning_level",
    "v3_embed_model",
    "v4_messages",
    "v5_memory_lifecycle",
    "v6_index_reuse",
    "v7_recovery_tables",
    "v8_provider_temperature",
    "v9_indexes_and_lazy_tables",
    "v10_message_exchanges",
    "v11_schedule_one_shot",
    "v12_embeddings_version",
    "v13_memory_provenance",
    "v14_operations",
    "v15_actions",
    "v16_lesson_area",
    "v17_lesson_match",
    "v18_summary_boundary",
    "v19_memory_supersedes",
    "v20_memory_importance",
    "v21_memory_links",
    "v22_summary_boundary_id",
    "v23_action_error",
    "v24_action_kind",
    "v25_memory_merged",
    "v26_message_tools",
    "v27_provider_subagent_model",
    "v28_operation_states",
    "v29_memory_scope_index",
    "v30_message_identity",
    "v31_grants",
    "v32_memory_trust_events",
    "v33_fact_provenance",
    "v34_extraction_jobs",
    "v35_history_search",
    "v36_tombstones_local_only",
    "v37_memory_time_entities",
    "v38_memory_receipt",
    "v39_provider_capabilities",
    "v40_tasks",
    "v41_index_chunk_provenance",
    "v42_artifacts",
    "v43_task_criteria",
    "v44_schedule_occurrences",
    "v45_knowledge_observations",
    "v46_file_version_content_hash",
    "v47_messages_warning",
    "v48_message_attachments",
    "v49_subagent_tasks",
];

pub const SCHEMA_VERSION: i64 = 49;

/// Runs pending migrations in order and records them in `grdb_migrations`.
pub fn migrate(conn: &mut Connection) -> Result<()> {
    // DatabaseMigrator creates this table before running any migration. Its exact
    // SQL is visible in `sqlite_master`, so it is created without IF NOT EXISTS.
    let has_ledger: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'grdb_migrations')",
        [],
        |row| row.get(0),
    )?;
    if !has_ledger {
        conn.execute_batch("CREATE TABLE grdb_migrations (identifier TEXT NOT NULL PRIMARY KEY)")?;
    }

    for (index, name) in MIGRATIONS.iter().enumerate() {
        let applied: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM grdb_migrations WHERE identifier = ?1)",
            [name],
            |row| row.get(0),
        )?;
        if applied {
            continue;
        }
        let tx = conn.transaction()?;
        apply_migration(&tx, index + 1)?;
        tx.execute(
            "INSERT INTO grdb_migrations (identifier) VALUES (?1)",
            [name],
        )?;
        tx.commit()?;
    }
    Ok(())
}

fn apply_migration(tx: &Transaction<'_>, version: usize) -> Result<()> {
    match version {
        1 => run(
            tx,
            r#"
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
            "#,
        ),
        2 => {
            if !has_column(tx, "providers", "reasoning_level")? {
                run(
                    tx,
                    r#"
                    ALTER TABLE providers
                    ADD COLUMN reasoning_level TEXT NOT NULL DEFAULT 'off';
                    "#,
                )?;
            }
            Ok(())
        }
        3 => {
            if !has_column(tx, "providers", "embed_model")? {
                run(tx, "ALTER TABLE providers ADD COLUMN embed_model TEXT;")
            } else {
                Ok(())
            }
        }
        4 => run(
            tx,
            r#"
            CREATE TABLE IF NOT EXISTS messages (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                role       TEXT NOT NULL,
                text       TEXT NOT NULL,
                reasoning  TEXT,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_messages_created ON messages(created_at);
            "#,
        ),
        5 => {
            if !has_column(tx, "memory", "pinned")? {
                tx.execute("ALTER TABLE memory ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;", [])?;
            }
            if !has_column(tx, "memory", "hits")? {
                tx.execute("ALTER TABLE memory ADD COLUMN hits INTEGER NOT NULL DEFAULT 0;", [])?;
            }
            if !has_column(tx, "memory", "last_used_at")? {
                tx.execute("ALTER TABLE memory ADD COLUMN last_used_at TEXT;", [])?;
            }
            Ok(())
        }
        6 => {
            if !has_column(tx, "memory", "content_hash")? {
                tx.execute("ALTER TABLE memory ADD COLUMN content_hash TEXT;", [])?;
            }
            run(
                tx,
                r#"
                CREATE INDEX IF NOT EXISTS idx_memory_hash ON memory(content_hash);
                CREATE INDEX IF NOT EXISTS idx_memory_source ON memory(source);

                CREATE TABLE IF NOT EXISTS indexed_files (
                    path       TEXT PRIMARY KEY,
                    hash       TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );
                "#,
            )
        }
        7 => run(
            tx,
            r#"
            CREATE TABLE IF NOT EXISTS file_versions (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                path       TEXT NOT NULL,
                stored_at  TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS trash (
                id            INTEGER PRIMARY KEY AUTOINCREMENT,
                original_path TEXT NOT NULL,
                stored_path   TEXT NOT NULL,
                created_at    TEXT NOT NULL,
                restored      INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_trash_restored ON trash(restored);
            "#,
        ),
        8 => {
            if !has_column(tx, "providers", "temperature")? {
                run(
                    tx,
                    r#"
                    ALTER TABLE providers
                    ADD COLUMN temperature REAL NOT NULL DEFAULT 0.2;
                    "#,
                )?;
            }
            Ok(())
        }
        9 => run(
            tx,
            r#"
            CREATE INDEX IF NOT EXISTS idx_embeddings_hash
                ON embeddings(ref_kind, text_hash);

            CREATE INDEX IF NOT EXISTS idx_versions_path
                ON file_versions(path, id DESC);

            CREATE INDEX IF NOT EXISTS idx_memory_pin_id
                ON memory(pinned DESC, id ASC);

            DROP INDEX IF EXISTS idx_messages_created;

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
            CREATE TABLE IF NOT EXISTS todos (
                id         INTEGER PRIMARY KEY CHECK (id = 1),
                payload    TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            "#,
        ),
        10 => {
            if !has_column(tx, "messages", "exchanges")? {
                tx.execute("ALTER TABLE messages ADD COLUMN exchanges TEXT;", [])?;
            }
            Ok(())
        }
        11 => {
            if !has_column(tx, "schedules", "fires_at")? {
                tx.execute("ALTER TABLE schedules ADD COLUMN fires_at TEXT;", [])?;
            }
            Ok(())
        }
        12 => run(
            tx,
            r#"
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
            "#,
        ),
        13 => {
            if !has_column(tx, "memory", "area")? {
                tx.execute(
                    "ALTER TABLE memory ADD COLUMN area TEXT NOT NULL DEFAULT 'fact';",
                    [],
                )?;
            }
            if !has_column(tx, "memory", "quote")? {
                tx.execute("ALTER TABLE memory ADD COLUMN quote TEXT;", [])?;
            }
            if !has_column(tx, "memory", "quote_message_id")? {
                tx.execute("ALTER TABLE memory ADD COLUMN quote_message_id TEXT;", [])?;
            }
            if !has_column(tx, "memory", "quote_verified")? {
                tx.execute(
                    "ALTER TABLE memory ADD COLUMN quote_verified INTEGER NOT NULL DEFAULT 0;",
                    [],
                )?;
            }
            run(
                tx,
                r#"
                UPDATE memory SET quote_verified = 1 WHERE quote_verified = 0;
                UPDATE memory SET area = 'preferences' WHERE kind IN ('preference', 'style');
                UPDATE memory SET area = 'people' WHERE kind IN ('person', 'people');
                UPDATE memory SET area = 'routines' WHERE kind IN ('routine', 'schedule');
                UPDATE memory SET area = 'lessons' WHERE kind IN ('lesson', 'correction');
                UPDATE memory SET area = 'decision' WHERE kind = 'decision';
                "#,
            )
        }
        14 => run(
            tx,
            r#"
            CREATE TABLE IF NOT EXISTS operations (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                tool       TEXT NOT NULL,
                args_hash  TEXT NOT NULL,
                claimed_at TEXT NOT NULL,
                outcome    TEXT NOT NULL DEFAULT 'done'
            );
            CREATE INDEX IF NOT EXISTS operations_lookup
                ON operations (tool, args_hash, claimed_at);
            "#,
        ),
        15 => run(
            tx,
            r#"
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
            "#,
        ),
        16 => run(
            tx,
            r#"
            UPDATE memory SET area = 'lessons', kind = 'lesson'
            WHERE area = 'preferences'
              AND (kind IN ('lesson', 'correction')
                   OR trim(content) LIKE 'не %'
                   OR trim(content) LIKE 'Не %'
                   OR trim(content) LIKE 'нельзя %'
                   OR trim(content) LIKE 'Нельзя %'
                   OR trim(content) LIKE 'никогда %'
                   OR trim(content) LIKE 'Никогда %')
            "#,
        ),
        17 => run(
            tx,
            r#"
            UPDATE memory SET area = 'lessons', kind = 'lesson'
            WHERE area = 'preferences'
              AND (
                   kind IN ('lesson', 'correction')
                   OR lower(content) LIKE '% нельзя %'
                   OR lower(content) LIKE '% запрещ%'
                   OR lower(content) LIKE '% никогда %'
                   OR lower(content) LIKE '% не %'
                 )
            "#,
        ),
        18 => run(
            tx,
            r#"
            CREATE TABLE IF NOT EXISTS chat_state (
                id              INTEGER PRIMARY KEY CHECK (id = 1),
                summarized_up_to INTEGER NOT NULL DEFAULT 0,
                updated_at      TEXT NOT NULL DEFAULT ''
            );
            INSERT OR IGNORE INTO chat_state (id, summarized_up_to, updated_at)
            VALUES (1, 0, '');
            "#,
        ),
        19 => {
            if !has_column(tx, "memory", "supersedes_id")? {
                tx.execute("ALTER TABLE memory ADD COLUMN supersedes_id INTEGER;", [])?;
            }
            tx.execute(
                "CREATE INDEX IF NOT EXISTS idx_memory_supersedes\n    ON memory(supersedes_id);",
                [],
            )?;
            Ok(())
        }
        20 => {
            if !has_column(tx, "memory", "importance")? {
                tx.execute(
                    "ALTER TABLE memory ADD COLUMN importance INTEGER NOT NULL DEFAULT 1;",
                    [],
                )?;
            }
            tx.execute(
                "CREATE INDEX IF NOT EXISTS idx_memory_importance\n    ON memory(importance, last_used_at);",
                [],
            )?;
            Ok(())
        }
        21 => run(
            tx,
            r#"
            CREATE TABLE IF NOT EXISTS memory_links (
                from_id    INTEGER NOT NULL,
                to_id      INTEGER NOT NULL,
                relation   TEXT NOT NULL DEFAULT 'related',
                created_at TEXT NOT NULL,
                PRIMARY KEY (from_id, to_id)
            );
            CREATE INDEX IF NOT EXISTS idx_memory_links_to ON memory_links(to_id);
            "#,
        ),
        22 => {
            if !has_column(tx, "chat_state", "covered_message_count")? {
                tx.execute(
                    "ALTER TABLE chat_state ADD COLUMN covered_message_count INTEGER NOT NULL DEFAULT 0;",
                    [],
                )?;
            }
            let legacy: i64 = tx
                .query_row(
                    "SELECT summarized_up_to FROM chat_state WHERE id = 1",
                    [],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or(0);
            let covered: i64 = tx
                .query_row(
                    "SELECT covered_message_count FROM chat_state WHERE id = 1",
                    [],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or(0);
            if legacy > 0 && covered == 0 {
                tx.execute(
                    "UPDATE chat_state SET covered_message_count = ?1 WHERE id = 1",
                    [legacy],
                )?;
                let boundary: i64 = tx
                    .query_row(
                        "SELECT id FROM messages ORDER BY id ASC LIMIT 1 OFFSET ?1",
                        [legacy.saturating_sub(1).max(0)],
                        |row| row.get(0),
                    )
                    .optional()?
                    .or(tx
                        .query_row("SELECT MAX(id) FROM messages", [], |row| row.get(0))
                        .optional()?
                        .flatten())
                    .unwrap_or(0);
                tx.execute(
                    "UPDATE chat_state SET summarized_up_to = ?1 WHERE id = 1",
                    [boundary],
                )?;
            }
            Ok(())
        }
        23 => {
            if !has_column(tx, "actions", "error")? {
                tx.execute("ALTER TABLE actions ADD COLUMN error TEXT;", [])?;
            }
            Ok(())
        }
        24 => {
            if !has_column(tx, "actions", "kind")? {
                tx.execute(
                    "ALTER TABLE actions ADD COLUMN kind TEXT NOT NULL DEFAULT 'tool';",
                    [],
                )?;
            }
            tx.execute(
                "UPDATE actions SET kind = 'model' WHERE tool = 'model' AND kind = 'tool';",
                [],
            )?;
            Ok(())
        }
        25 => run(
            tx,
            r#"
            ALTER TABLE memory ADD COLUMN merged_into INTEGER REFERENCES memory(id);
            ALTER TABLE memory ADD COLUMN archived INTEGER NOT NULL DEFAULT 0;
            CREATE INDEX memory_merged_into ON memory(merged_into);
            "#,
        ),
        26 => {
            if !has_column(tx, "messages", "tools")? {
                tx.execute("ALTER TABLE messages ADD COLUMN tools TEXT;", [])?;
            }
            Ok(())
        }
        27 => {
            if !has_column(tx, "providers", "subagent_model")? {
                tx.execute("ALTER TABLE providers ADD COLUMN subagent_model TEXT;", [])?;
            }
            Ok(())
        }
        28 => {
            if !has_column(tx, "operations", "state")? {
                run(
                    tx,
                    r#"
                    ALTER TABLE operations ADD COLUMN state TEXT NOT NULL DEFAULT 'legacy';
                    ALTER TABLE operations ADD COLUMN operation_id TEXT;
                    ALTER TABLE operations ADD COLUMN workspace TEXT;
                    ALTER TABLE operations ADD COLUMN target TEXT;
                    ALTER TABLE operations ADD COLUMN hash_version INTEGER NOT NULL DEFAULT 0;
                    ALTER TABLE operations ADD COLUMN finished_at TEXT;
                    ALTER TABLE operations ADD COLUMN note TEXT;
                    UPDATE operations SET state = CASE outcome
                        WHEN 'unknown' THEN 'unknown'
                        WHEN 'failed' THEN 'failed'
                        ELSE 'legacy' END;
                    "#,
                )?;
            }
            Ok(())
        }
        29 => {
            tx.execute(
                "CREATE INDEX IF NOT EXISTS memory_scope_root\n    ON memory (scope, workspace_root);",
                [],
            )?;
            Ok(())
        }
        30 => {
            if !has_column(tx, "messages", "client_id")? {
                run(
                    tx,
                    r#"
                    ALTER TABLE messages ADD COLUMN client_id TEXT;
                    ALTER TABLE messages ADD COLUMN run_id TEXT;
                    ALTER TABLE messages ADD COLUMN status TEXT NOT NULL DEFAULT 'complete';
                    ALTER TABLE messages ADD COLUMN sequence INTEGER;
                    ALTER TABLE messages ADD COLUMN updated_at TEXT;
                    UPDATE messages SET client_id = 'legacy-' || id,
                        sequence = id, updated_at = created_at;
                    CREATE UNIQUE INDEX IF NOT EXISTS messages_client_id
                        ON messages (client_id);
                    "#,
                )?;
            }
            Ok(())
        }
        31 => run(
            tx,
            r#"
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
            CREATE INDEX IF NOT EXISTS grants_task ON grants (task_id, revoked_at);
            "#,
        ),
        32 => {
            if !has_column(tx, "memory", "trust")? {
                run(
                    tx,
                    r#"
                    ALTER TABLE memory ADD COLUMN trust TEXT NOT NULL DEFAULT 'unverified';
                    UPDATE memory SET trust = CASE WHEN quote_verified = 1
                        THEN 'confirmed' ELSE 'unverified' END;
                    "#,
                )?;
            }
            run(
                tx,
                r#"
                CREATE TABLE IF NOT EXISTS memory_events (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    memory_id INTEGER NOT NULL,
                    kind TEXT NOT NULL,
                    request_id TEXT,
                    at TEXT NOT NULL,
                    reason TEXT
                );
                CREATE INDEX IF NOT EXISTS memory_events_memory
                    ON memory_events (memory_id, kind, at);
                "#,
            )
        }
        33 => {
            if !has_column(tx, "memory", "source_client_id")? {
                run(
                    tx,
                    r#"
                    ALTER TABLE memory ADD COLUMN source_client_id TEXT;
                    ALTER TABLE memory ADD COLUMN quote_start INTEGER;
                    ALTER TABLE memory ADD COLUMN quote_end INTEGER;
                    ALTER TABLE memory ADD COLUMN quote_hash TEXT;
                    ALTER TABLE memory ADD COLUMN subject TEXT;
                    ALTER TABLE memory ADD COLUMN acquisition TEXT NOT NULL DEFAULT 'legacy';
                    ALTER TABLE memory ADD COLUMN meaning_verified INTEGER NOT NULL DEFAULT 0;
                    CREATE INDEX IF NOT EXISTS memory_source ON memory (source_client_id, quote_hash);
                    "#,
                )?;
            }
            Ok(())
        }
        34 => run(
            tx,
            r#"
            CREATE TABLE IF NOT EXISTS extraction_jobs (
                source_ids TEXT NOT NULL PRIMARY KEY,
                error TEXT,
                attempts INTEGER NOT NULL DEFAULT 0,
                status TEXT NOT NULL DEFAULT 'pending',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            "#,
        ),
        35 => {
            if !has_column(tx, "messages", "project_id")? {
                tx.execute("ALTER TABLE messages ADD COLUMN project_id TEXT;", [])?;
            }
            run(
                tx,
                r#"
                CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                    text, content = 'messages', content_rowid = 'id',
                    tokenize = 'unicode61 remove_diacritics 2'
                );
                CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts_vocab
                    USING fts5vocab(messages_fts, 'row');
                CREATE TRIGGER IF NOT EXISTS messages_fts_ai AFTER INSERT ON messages BEGIN
                    INSERT INTO messages_fts(rowid, text) VALUES (new.id, new.text);
                END;
                CREATE TRIGGER IF NOT EXISTS messages_fts_ad AFTER DELETE ON messages BEGIN
                    INSERT INTO messages_fts(messages_fts, rowid, text)
                    VALUES ('delete', old.id, old.text);
                END;
                CREATE TRIGGER IF NOT EXISTS messages_fts_au AFTER UPDATE OF text ON messages
                BEGIN
                    INSERT INTO messages_fts(messages_fts, rowid, text)
                    VALUES ('delete', old.id, old.text);
                    INSERT INTO messages_fts(rowid, text) VALUES (new.id, new.text);
                END;
                INSERT INTO messages_fts(messages_fts) VALUES('rebuild');
                CREATE INDEX IF NOT EXISTS messages_project ON messages (project_id, id);
                "#,
            )
        }
        36 => {
            if !has_column(tx, "memory", "local_only")? {
                tx.execute(
                    "ALTER TABLE memory ADD COLUMN local_only INTEGER NOT NULL DEFAULT 0;",
                    [],
                )?;
            }
            run(
                tx,
                r#"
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
                CREATE INDEX IF NOT EXISTS memory_tombstones_hash
                    ON memory_tombstones (content_hash);
                CREATE INDEX IF NOT EXISTS memory_tombstones_source
                    ON memory_tombstones (source_client_id, quote_hash);
                "#,
            )
        }
        37 => {
            if !has_column(tx, "memory", "observed_at")? {
                run(
                    tx,
                    r#"
                    ALTER TABLE memory ADD COLUMN observed_at TEXT;
                    ALTER TABLE memory ADD COLUMN valid_from TEXT;
                    ALTER TABLE memory ADD COLUMN valid_to TEXT;
                    ALTER TABLE memory ADD COLUMN claim_type TEXT NOT NULL DEFAULT 'fact';
                    ALTER TABLE memory ADD COLUMN entity_id INTEGER;
                    UPDATE memory SET observed_at = created_at;
                    "#,
                )?;
            }
            run(
                tx,
                r#"
                CREATE TABLE IF NOT EXISTS entities (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    canonical TEXT NOT NULL,
                    scope TEXT NOT NULL,
                    workspace_root TEXT,
                    created_at TEXT NOT NULL,
                    UNIQUE (canonical, scope, workspace_root)
                );
                CREATE TABLE IF NOT EXISTS entity_aliases (
                    alias TEXT NOT NULL,
                    entity_id INTEGER NOT NULL,
                    PRIMARY KEY (alias, entity_id)
                );
                CREATE INDEX IF NOT EXISTS memory_entity ON memory (entity_id);
                "#,
            )
        }
        38 => {
            if !has_column(tx, "messages", "memory_receipt")? {
                tx.execute("ALTER TABLE messages ADD COLUMN memory_receipt TEXT;", [])?;
            }
            Ok(())
        }
        39 => {
            if !has_column(tx, "providers", "capabilities_json")? {
                tx.execute("ALTER TABLE providers ADD COLUMN capabilities_json TEXT;", [])?;
            }
            Ok(())
        }
        40 => run(
            tx,
            r#"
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
            "#,
        ),
        41 => {
            if !has_column(tx, "memory", "line_start")? {
                run(
                    tx,
                    r#"
                    ALTER TABLE memory ADD COLUMN line_start INTEGER;
                    ALTER TABLE memory ADD COLUMN line_end INTEGER;
                    ALTER TABLE memory ADD COLUMN chunk_ordinal INTEGER;
                    "#,
                )?;
            }
            Ok(())
        }
        42 => run(
            tx,
            r#"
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
            CREATE INDEX IF NOT EXISTS artifacts_hash ON artifacts (sha256);
            CREATE TABLE IF NOT EXISTS artifact_chunks (
                artifact_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                page INTEGER,
                start_offset INTEGER NOT NULL,
                end_offset INTEGER NOT NULL,
                text TEXT NOT NULL,
                PRIMARY KEY (artifact_id, ordinal)
            );
            CREATE INDEX IF NOT EXISTS artifact_scope ON artifacts (scope, workspace_root);
            "#,
        ),
        43 => {
            if !has_column(tx, "tasks", "criteria_json")? {
                tx.execute(
                    "ALTER TABLE tasks ADD COLUMN criteria_json TEXT NOT NULL DEFAULT '[]';",
                    [],
                )?;
            }
            Ok(())
        }
        44 => {
            if !has_column(tx, "schedules", "kind")? {
                run(
                    tx,
                    r#"
                    ALTER TABLE schedules ADD COLUMN kind TEXT NOT NULL DEFAULT 'action';
                    ALTER TABLE schedules ADD COLUMN workspace TEXT;
                    ALTER TABLE schedules ADD COLUMN missed_policy TEXT NOT NULL DEFAULT 'skip';
                    "#,
                )?;
            }
            run(
                tx,
                r#"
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
                CREATE INDEX IF NOT EXISTS occurrence_status
                    ON schedule_occurrences (status, due_at);
                "#,
            )
        }
        45 => run(
            tx,
            r#"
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
            CREATE INDEX IF NOT EXISTS knowledge_url ON knowledge_observations (url, created_at);
            "#,
        ),
        46 => {
            if !has_column(tx, "file_versions", "content_hash")? {
                tx.execute(
                    "ALTER TABLE file_versions ADD COLUMN content_hash TEXT;",
                    [],
                )?;
            }
            Ok(())
        }
        47 => {
            if !has_column(tx, "messages", "warning")? {
                tx.execute("ALTER TABLE messages ADD COLUMN warning TEXT;", [])?;
            }
            Ok(())
        }
        48 => {
            if !has_column(tx, "messages", "attachments")? {
                tx.execute("ALTER TABLE messages ADD COLUMN attachments TEXT;", [])?;
            }
            Ok(())
        }
        49 => {
            if !has_column(tx, "messages", "kind")? {
                tx.execute("ALTER TABLE messages ADD COLUMN kind TEXT;", [])?;
            }
            if !has_column(tx, "messages", "task_id")? {
                tx.execute("ALTER TABLE messages ADD COLUMN task_id TEXT;", [])?;
            }
            run(
                tx,
                r#"
                CREATE TABLE IF NOT EXISTS subagent_tasks (
                    id                  TEXT PRIMARY KEY,
                    prompt              TEXT NOT NULL,
                    summary             TEXT NOT NULL DEFAULT '',
                    status              TEXT NOT NULL DEFAULT 'running',
                    error               TEXT,
                    request_message_id  INTEGER,
                    report_message_id   INTEGER,
                    created_at          TEXT NOT NULL,
                    updated_at          TEXT NOT NULL,
                    finished_at         TEXT
                );
                CREATE INDEX IF NOT EXISTS idx_subagent_tasks_status ON subagent_tasks(status);
                "#,
            )
        }
        _ => Ok(()),
    }
}

fn has_column(tx: &Transaction<'_>, table: &str, column: &str) -> Result<bool> {
    let mut stmt = tx.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Executes a raw SQL block after stripping the common indentation added by
/// Rust source formatting. Swift multiline literals strip the same margin, so
/// SQLite stores byte-identical CREATE statements in `sqlite_master`.
fn run(tx: &Transaction<'_>, sql: &str) -> Result<()> {
    tx.execute_batch(&dedent(sql))
}

fn dedent(sql: &str) -> String {
    let lines: Vec<&str> = sql.lines().collect();
    let first = lines.iter().position(|line| !line.trim().is_empty());
    let last = lines.iter().rposition(|line| !line.trim().is_empty());
    let Some(start) = first else { return String::new() };
    let end = last.unwrap_or(start);
    let margin = lines[start..=end]
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.len() - line.trim_start().len())
        .min()
        .unwrap_or(0);
    let mut out = String::new();
    for line in &lines[start..=end] {
        if line.trim().is_empty() {
            out.push('\n');
        } else {
            out.push_str(&line[margin..]);
            out.push('\n');
        }
    }
    // execute_batch accepts the trailing newline, but dropping it keeps the SQL
    // identical to Swift's multiline literal, which has no final newline.
    if out.ends_with('\n') {
        out.pop();
    }
    out
}

/// Returns a stable list of `(type, name, tbl_name, sql)` from `sqlite_master`.
pub fn schema_snapshot(conn: &Connection) -> Result<Vec<(String, String, String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT type, name, tbl_name, COALESCE(sql, '') FROM sqlite_master ORDER BY type, name",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    })?;
    rows.collect()
}
