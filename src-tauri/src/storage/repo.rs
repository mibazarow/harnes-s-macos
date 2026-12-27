//! Phase-1 CRUD over the shared schema. Service-level rules (ranking, scheduling,
//! embeddings) are layered on top in later phases; this module owns the exact SQL
//! seams and keeps the Swift-compatible fields and defaults intact.

use super::{
    iso8601_from_epoch, now_epoch_seconds, now_iso8601, parse_iso8601, sha256_hex, Result, Storage,
    StorageError,
};
use rusqlite::{params, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

// ---------- providers ----------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Provider {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub base_url: String,
    pub auth_kind: String,
    pub auth_header: Option<String>,
    pub api_key: String,
    pub models_json: Option<String>,
    pub default_model: Option<String>,
    pub cheap_model: Option<String>,
    pub embed_model: Option<String>,
    pub headers_json: Option<String>,
    pub context_window: i64,
    pub input_price: Option<f64>,
    pub output_price: Option<f64>,
    pub enabled: bool,
    pub is_default: bool,
    pub health: String,
    pub last_check_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub reasoning_level: String,
    pub temperature: f64,
    pub subagent_model: Option<String>,
    pub capabilities_json: Option<String>,
}

impl Provider {
    pub fn new(name: &str, base_url: &str) -> Self {
        let now = now_iso8601();
        Self {
            id: uuid_like(),
            name: name.into(),
            kind: "openai_compatible".into(),
            base_url: base_url.into(),
            auth_kind: "bearer".into(),
            auth_header: None,
            api_key: String::new(),
            models_json: None,
            default_model: None,
            cheap_model: None,
            embed_model: None,
            headers_json: None,
            context_window: 128_000,
            input_price: None,
            output_price: None,
            enabled: true,
            is_default: false,
            health: "unknown".into(),
            last_check_at: None,
            created_at: now.clone(),
            updated_at: now,
            reasoning_level: "off".into(),
            temperature: 0.2,
            subagent_model: None,
            capabilities_json: None,
        }
    }
}

fn provider_from_row(row: &Row<'_>) -> rusqlite::Result<Provider> {
    Ok(Provider {
        id: row.get("id")?,
        name: row.get("name")?,
        kind: row.get("kind")?,
        base_url: row.get("base_url")?,
        auth_kind: row.get("auth_kind")?,
        auth_header: row.get("auth_header")?,
        api_key: row.get::<_, Option<String>>("api_key")?.unwrap_or_default(),
        models_json: row.get("models_json")?,
        default_model: row.get("default_model")?,
        cheap_model: row.get("cheap_model")?,
        embed_model: row.get("embed_model")?,
        headers_json: row.get("headers_json")?,
        context_window: row.get("context_window")?,
        input_price: row.get("input_price")?,
        output_price: row.get("output_price")?,
        enabled: row.get::<_, i64>("enabled")? != 0,
        is_default: row.get::<_, i64>("is_default")? != 0,
        health: row.get("health")?,
        last_check_at: row.get("last_check_at")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        reasoning_level: row.get("reasoning_level")?,
        temperature: row.get("temperature")?,
        subagent_model: row.get("subagent_model")?,
        capabilities_json: row.get("capabilities_json")?,
    })
}

// ---------- messages ----------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Message {
    pub id: i64,
    pub role: String,
    pub text: String,
    pub reasoning: Option<String>,
    pub created_at: String,
    pub exchanges: Option<String>,
    pub tools: Option<String>,
    pub client_id: Option<String>,
    pub run_id: Option<String>,
    pub status: String,
    pub sequence: Option<i64>,
    pub updated_at: Option<String>,
    pub project_id: Option<String>,
    pub memory_receipt: Option<String>,
    pub warning: Option<String>,
    pub attachments: Option<String>,
    pub kind: Option<String>,
    pub task_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct NewMessage {
    pub role: String,
    pub text: String,
    pub reasoning: Option<String>,
    pub client_id: Option<String>,
    pub run_id: Option<String>,
    pub project_id: Option<String>,
    pub warning: Option<String>,
    pub attachments: Option<String>,
    pub kind: Option<String>,
    pub task_id: Option<String>,
    /// Empty means the historical `complete` status.
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SubagentTask {
    pub id: String,
    pub prompt: String,
    pub summary: String,
    /// `running`, `complete`, `failed` or `cancelled`.
    pub status: String,
    pub error: Option<String>,
    pub request_message_id: Option<i64>,
    pub report_message_id: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
    pub finished_at: Option<String>,
}

fn subagent_task_from_row(row: &Row<'_>) -> rusqlite::Result<SubagentTask> {
    Ok(SubagentTask {
        id: row.get("id")?,
        prompt: row.get("prompt")?,
        summary: row.get("summary")?,
        status: row.get("status")?,
        error: row.get("error")?,
        request_message_id: row.get("request_message_id")?,
        report_message_id: row.get("report_message_id")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        finished_at: row.get("finished_at")?,
    })
}

pub const INTERRUPTED_MESSAGE_WARNING: &str =
    "Прервано: приложение закрылось во время выполнения ответа.";
pub const INTERRUPTED_SUBAGENT_ERROR: &str =
    "Прервано: приложение закрылось во время выполнения задачи субагента.";

fn message_from_row(row: &Row<'_>) -> rusqlite::Result<Message> {
    Ok(Message {
        id: row.get("id")?,
        role: row.get("role")?,
        text: row.get("text")?,
        reasoning: row.get("reasoning")?,
        created_at: row.get("created_at")?,
        exchanges: row.get("exchanges")?,
        tools: row.get("tools")?,
        client_id: row.get("client_id")?,
        run_id: row.get("run_id")?,
        status: row.get("status")?,
        sequence: row.get("sequence")?,
        updated_at: row.get("updated_at")?,
        project_id: row.get("project_id")?,
        memory_receipt: row.get("memory_receipt")?,
        warning: row.get("warning")?,
        attachments: row.get("attachments")?,
        kind: row.get("kind")?,
        task_id: row.get("task_id")?,
    })
}

// ---------- memory ----------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryRecord {
    pub id: i64,
    pub scope: String,
    pub workspace_root: Option<String>,
    pub content: String,
    pub kind: String,
    pub tags: String,
    pub source: Option<String>,
    pub confidence: f64,
    pub created_at: String,
    pub updated_at: String,
    pub pinned: bool,
    pub hits: i64,
    pub last_used_at: Option<String>,
    pub content_hash: Option<String>,
    pub area: String,
    pub quote: Option<String>,
    pub quote_message_id: Option<String>,
    pub quote_verified: bool,
    pub supersedes_id: Option<i64>,
    pub importance: i64,
    pub merged_into: Option<i64>,
    pub archived: bool,
    pub trust: String,
    pub source_client_id: Option<String>,
    pub quote_start: Option<i64>,
    pub quote_end: Option<i64>,
    pub quote_hash: Option<String>,
    pub subject: Option<String>,
    pub acquisition: String,
    pub meaning_verified: bool,
    pub local_only: bool,
    pub observed_at: Option<String>,
    pub valid_from: Option<String>,
    pub valid_to: Option<String>,
    pub claim_type: String,
    pub entity_id: Option<i64>,
    pub line_start: Option<i64>,
    pub line_end: Option<i64>,
    pub chunk_ordinal: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct MemoryInput {
    pub content: String,
    pub scope: String,
    pub workspace_root: Option<String>,
    pub kind: String,
    pub tags: String,
    pub source: Option<String>,
    pub area: String,
    pub pinned: bool,
    pub importance: i64,
    pub local_only: bool,
    pub trust: String,
    pub quote: Option<String>,
    pub observed_at: Option<String>,
    pub valid_from: Option<String>,
    pub valid_to: Option<String>,
    pub claim_type: String,
}

impl MemoryInput {
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            scope: "user".into(),
            workspace_root: None,
            kind: "fact".into(),
            tags: "[]".into(),
            source: None,
            area: "fact".into(),
            pinned: false,
            importance: 1,
            local_only: false,
            trust: "unverified".into(),
            quote: None,
            observed_at: None,
            valid_from: None,
            valid_to: None,
            claim_type: "fact".into(),
        }
    }
}

fn memory_from_row(row: &Row<'_>) -> rusqlite::Result<MemoryRecord> {
    Ok(MemoryRecord {
        id: row.get("id")?,
        scope: row.get("scope")?,
        workspace_root: row.get("workspace_root")?,
        content: row.get("content")?,
        kind: row.get("kind")?,
        tags: row.get("tags")?,
        source: row.get("source")?,
        confidence: row.get("confidence")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        pinned: row.get::<_, i64>("pinned")? != 0,
        hits: row.get("hits")?,
        last_used_at: row.get("last_used_at")?,
        content_hash: row.get("content_hash")?,
        area: row.get("area")?,
        quote: row.get("quote")?,
        quote_message_id: row.get("quote_message_id")?,
        quote_verified: row.get::<_, i64>("quote_verified")? != 0,
        supersedes_id: row.get("supersedes_id")?,
        importance: row.get("importance")?,
        merged_into: row.get("merged_into")?,
        archived: row.get::<_, i64>("archived")? != 0,
        trust: row.get("trust")?,
        source_client_id: row.get("source_client_id")?,
        quote_start: row.get("quote_start")?,
        quote_end: row.get("quote_end")?,
        quote_hash: row.get("quote_hash")?,
        subject: row.get("subject")?,
        acquisition: row.get("acquisition")?,
        meaning_verified: row.get::<_, i64>("meaning_verified")? != 0,
        local_only: row.get::<_, i64>("local_only")? != 0,
        observed_at: row.get("observed_at")?,
        valid_from: row.get("valid_from")?,
        valid_to: row.get("valid_to")?,
        claim_type: row.get("claim_type")?,
        entity_id: row.get("entity_id")?,
        line_start: row.get("line_start")?,
        line_end: row.get("line_end")?,
        chunk_ordinal: row.get("chunk_ordinal")?,
    })
}

// ---------- other tables ----------

pub fn memory_from_row_public(row: &Row<'_>) -> rusqlite::Result<MemoryRecord> {
    memory_from_row(row)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SecretMasked {
    pub id: i64,
    pub alias: String,
    pub masked: String,
    pub note: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Schedule {
    pub id: i64,
    pub title: String,
    pub prompt: String,
    pub interval_minutes: i64,
    pub last_run_at: Option<String>,
    pub next_run_at: String,
    pub enabled: bool,
    pub last_result: Option<String>,
    pub fires_at: Option<String>,
    pub kind: String,
    pub workspace: Option<String>,
    pub missed_policy: String,
}

impl Schedule {
    /// One-shot schedules carry zero interval (Swift v11/v44 contract).
    pub fn is_one_shot(&self) -> bool {
        self.interval_minutes == 0
    }
}

#[derive(Debug, Clone)]
pub struct ScheduleInput {
    pub title: String,
    pub prompt: String,
    pub interval_minutes: i64,
    pub next_run_at: String,
    pub fires_at: Option<String>,
    pub kind: String,
    pub workspace: Option<String>,
    pub missed_policy: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScheduleOccurrence {
    pub id: String,
    pub schedule_id: i64,
    pub due_at: String,
    pub status: String,
    pub kind: String,
    pub title: String,
    pub prompt: String,
    pub workspace: Option<String>,
    pub task_id: Option<String>,
    pub result: Option<String>,
    pub claimed_at: Option<String>,
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Artifact {
    pub id: String,
    pub sha256: String,
    pub name: String,
    pub mime: String,
    pub bytes: i64,
    pub scope: String,
    pub workspace_root: Option<String>,
    pub source: String,
    pub stored_path: String,
    pub created_at: String,
    pub deleted_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FileVersion {
    pub id: i64,
    pub path: String,
    pub stored_at: String,
    pub created_at: String,
    #[serde(default)]
    pub content_hash: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub rows_deleted: usize,
    pub files_deleted: usize,
    pub errors: usize,
}

/// Snapshot file for a version row: `stored_at` when it is an existing path, else
/// the legacy `<sha256(path)>.v<id>` name under the versions directory. Returns the
/// preferred path even when the file is missing so callers can report/clean it.
pub fn resolve_version_file(
    versions_dir: Option<&Path>,
    path: &str,
    version: &FileVersion,
) -> Option<PathBuf> {
    let stored = PathBuf::from(&version.stored_at);
    if !version.stored_at.trim().is_empty() && stored.is_file() {
        return Some(stored);
    }
    if let Some(dir) = versions_dir {
        let legacy = dir.join(format!("{}.v{}", sha256_hex(path.as_bytes()), version.id));
        if legacy.is_file() {
            return Some(legacy);
        }
    }
    if !version.stored_at.trim().is_empty() {
        Some(stored)
    } else {
        None
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Operation {
    pub id: i64,
    pub tool: String,
    pub args_hash: String,
    pub claimed_at: String,
    pub outcome: String,
    pub state: String,
    pub operation_id: Option<String>,
    pub workspace: Option<String>,
    pub target: Option<String>,
    pub hash_version: i64,
    pub finished_at: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Action {
    pub id: i64,
    pub session_id: String,
    pub message_id: String,
    pub step: i64,
    pub at: String,
    pub tool: String,
    pub args_summary: String,
    pub outcome: String,
    pub model: String,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cost_usd: f64,
    pub because_kind: String,
    pub because_quote: String,
    pub error: Option<String>,
    pub kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Task {
    pub id: String,
    pub goal: String,
    pub constraints_json: String,
    pub workspace: String,
    pub status: String,
    pub last_step: Option<String>,
    pub waiting_for: Option<String>,
    pub next_step: Option<String>,
    pub checkpoint: Option<String>,
    pub run_id: Option<String>,
    pub evidence: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub criteria_json: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Grant {
    pub id: i64,
    pub approval_id: String,
    pub task_id: Option<String>,
    pub tool: String,
    pub action: Option<String>,
    pub target: Option<String>,
    pub workspace: Option<String>,
    pub args_hash: Option<String>,
    pub scope: String,
    pub source: String,
    pub created_at: String,
    pub expires_at: String,
    pub used_at: Option<String>,
    pub revoked_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Todo {
    pub id: i64,
    pub payload: String,
    pub updated_at: String,
}

impl Storage {
    // ----- app_state -----

    pub fn get_state(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM app_state WHERE key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn set_state(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO app_state (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn delete_state(&self, key: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM app_state WHERE key = ?1", [key])?;
        Ok(())
    }

    // ----- providers -----

    pub fn list_providers(&self) -> Result<Vec<Provider>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM providers ORDER BY is_default DESC, name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], provider_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_provider(&self, id: &str) -> Result<Option<Provider>> {
        Ok(self
            .conn
            .query_row("SELECT * FROM providers WHERE id = ?1", [id], provider_from_row)
            .optional()?)
    }

    pub fn save_provider(&mut self, mut provider: Provider) -> Result<Provider> {
        provider.name = provider.name.trim().to_string();
        provider.base_url = provider.base_url.trim().to_string();
        if provider.name.is_empty() {
            return Err(StorageError::Invalid(
                "Название провайдера не может быть пустым.".into(),
            ));
        }
        if !provider.base_url.contains("://") {
            return Err(StorageError::Invalid(
                "Base URL должен быть полным адресом, например https://api.example.com/v1".into(),
            ));
        }
        provider.updated_at = now_iso8601();
        let tx = self.conn.transaction()?;
        let old_url: Option<String> = tx
            .query_row(
                "SELECT base_url FROM providers WHERE id = ?1",
                [&provider.id],
                |row| row.get(0),
            )
            .optional()?;
        if old_url.as_deref() != Some(provider.base_url.as_str()) && old_url.is_some() {
            provider.capabilities_json = None;
        }
        let count: i64 = tx.query_row("SELECT COUNT(*) FROM providers", [], |row| row.get(0))?;
        if count == 0 && old_url.is_none() {
            provider.is_default = true;
        }
        if provider.is_default {
            tx.execute("UPDATE providers SET is_default = 0", [])?;
        }
        tx.execute(
            r#"INSERT INTO providers (
                id, name, kind, base_url, auth_kind, auth_header, api_key, models_json,
                default_model, cheap_model, embed_model, headers_json, context_window,
                input_price, output_price, enabled, is_default, health, last_check_at,
                created_at, updated_at, reasoning_level, temperature, subagent_model,
                capabilities_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25)
            ON CONFLICT(id) DO UPDATE SET
                name = excluded.name, kind = excluded.kind, base_url = excluded.base_url,
                auth_kind = excluded.auth_kind, auth_header = excluded.auth_header,
                api_key = excluded.api_key, models_json = excluded.models_json,
                default_model = excluded.default_model, cheap_model = excluded.cheap_model,
                embed_model = excluded.embed_model, headers_json = excluded.headers_json,
                context_window = excluded.context_window, input_price = excluded.input_price,
                output_price = excluded.output_price, enabled = excluded.enabled,
                is_default = excluded.is_default, health = excluded.health,
                last_check_at = excluded.last_check_at, updated_at = excluded.updated_at,
                reasoning_level = excluded.reasoning_level, temperature = excluded.temperature,
                subagent_model = excluded.subagent_model,
                capabilities_json = excluded.capabilities_json"#,
            params![
                provider.id,
                provider.name,
                provider.kind,
                provider.base_url,
                provider.auth_kind,
                provider.auth_header,
                provider.api_key,
                provider.models_json,
                provider.default_model,
                provider.cheap_model,
                provider.embed_model,
                provider.headers_json,
                provider.context_window,
                provider.input_price,
                provider.output_price,
                provider.enabled as i64,
                provider.is_default as i64,
                provider.health,
                provider.last_check_at,
                provider.created_at,
                provider.updated_at,
                provider.reasoning_level,
                provider.temperature,
                provider.subagent_model,
                provider.capabilities_json,
            ],
        )?;
        tx.commit()?;
        Ok(provider)
    }

    pub fn delete_provider(&mut self, id: &str) -> Result<()> {
        let tx = self.conn.transaction()?;
        let was_default: bool = tx
            .query_row(
                "SELECT is_default FROM providers WHERE id = ?1",
                [id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .map(|value| value != 0)
            .unwrap_or(false);
        tx.execute("DELETE FROM providers WHERE id = ?1", [id])?;
        if was_default {
            let next: Option<String> = tx
                .query_row(
                    "SELECT id FROM providers ORDER BY created_at LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(next) = next {
                tx.execute(
                    "UPDATE providers SET is_default = 1 WHERE id = ?1",
                    [next],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn set_default_provider(&self, id: &str) -> Result<()> {
        self.conn.execute("UPDATE providers SET is_default = 0", [])?;
        self.conn.execute(
            "UPDATE providers SET is_default = 1, updated_at = ?1 WHERE id = ?2",
            params![now_iso8601(), id],
        )?;
        Ok(())
    }

    // ----- messages -----

    pub fn add_message(&self, message: NewMessage) -> Result<Message> {
        let now = now_iso8601();
        let next_sequence: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(sequence), 0) + 1 FROM messages",
            [],
            |row| row.get(0),
        )?;
        let status = if message.status.trim().is_empty() {
            "complete"
        } else {
            message.status.trim()
        };
        self.conn.execute(
            r#"INSERT INTO messages (
                role, text, reasoning, created_at, client_id, run_id, status,
                sequence, updated_at, project_id, warning, attachments, kind, task_id
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?4, ?9, ?10, ?11, ?12, ?13)"#,
            params![
                message.role,
                message.text,
                message.reasoning,
                now,
                message.client_id,
                message.run_id,
                status,
                next_sequence,
                message.project_id,
                message.warning,
                message.attachments,
                message.kind,
                message.task_id,
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        self.get_message(id)?
            .ok_or_else(|| StorageError::Invalid("сообщение не записалось".into()))
    }

    /// Persists live answer progress for a message created with status `running`.
    pub fn update_message_progress(
        &self,
        id: i64,
        text: &str,
        reasoning: Option<&str>,
        tools: Option<&str>,
        now: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE messages
             SET text = ?1, reasoning = ?2, tools = ?3, updated_at = ?4, status = 'running'
             WHERE id = ?5",
            params![text, reasoning, tools, now, id],
        )?;
        Ok(())
    }

    /// Finalizes a streamed assistant message.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_message(
        &self,
        id: i64,
        text: &str,
        reasoning: Option<&str>,
        tools: Option<&str>,
        warning: Option<&str>,
        status: &str,
        now: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE messages
             SET text = ?1, reasoning = ?2, tools = ?3, warning = ?4, status = ?5,
                 updated_at = ?6
             WHERE id = ?7",
            params![text, reasoning, tools, warning, status, now, id],
        )?;
        Ok(())
    }

    /// Closes assistant messages left in `running` by a killed or crashed process.
    /// Partial text, reasoning and tool events are preserved; the missing warning
    /// is filled in and a turn without any visible output gets an honest placeholder.
    pub fn recover_interrupted_messages(&self, now: &str) -> Result<usize> {
        let changed = self.conn.execute(
            "UPDATE messages
             SET status = 'interrupted',
                 updated_at = ?1,
                 warning = CASE
                     WHEN warning IS NULL OR trim(warning) = '' THEN ?2
                     ELSE warning
                 END,
                 text = CASE
                     WHEN trim(text) = '' AND reasoning IS NULL
                          AND (tools IS NULL OR trim(tools) IN ('', '[]'))
                     THEN '_Ответ прерван._'
                     ELSE text
                 END
             WHERE role = 'assistant' AND status = 'running'",
            params![now, INTERRUPTED_MESSAGE_WARNING],
        )?;
        Ok(changed)
    }

    pub fn get_message(&self, id: i64) -> Result<Option<Message>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM messages WHERE id = ?1",
                [id],
                message_from_row,
            )
            .optional()?)
    }

    pub fn list_messages(&self, limit: i64) -> Result<Vec<Message>> {
        self.list_messages_page(limit, None)
    }

    /// One page of transcript, newest first. `before_id` loads the next older page
    /// (`id < before_id`), so the UI can show the latest N messages and append earlier
    /// ones only when the person scrolls up.
    pub fn list_messages_page(&self, limit: i64, before_id: Option<i64>) -> Result<Vec<Message>> {
        let limit = limit.clamp(1, 500);
        if let Some(before) = before_id {
            let mut stmt = self.conn.prepare(
                "SELECT * FROM messages WHERE id < ?1 ORDER BY id DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(rusqlite::params![before, limit], message_from_row)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT * FROM messages ORDER BY id DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map([limit], message_from_row)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        }
    }

    pub fn delete_message(&self, id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM messages WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn search_messages(&self, query: &str, limit: i64) -> Result<Vec<Message>> {
        let mut stmt = self.conn.prepare(
            "SELECT m.* FROM messages_fts f JOIN messages m ON m.id = f.rowid
             WHERE messages_fts MATCH ?1 ORDER BY m.id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![query, limit], message_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    // ----- subagent tasks -----

    pub fn add_subagent_task(&self, task: SubagentTask) -> Result<SubagentTask> {
        self.conn.execute(
            r#"INSERT INTO subagent_tasks (
                id, prompt, summary, status, error, request_message_id,
                report_message_id, created_at, updated_at, finished_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)"#,
            params![
                task.id,
                task.prompt,
                task.summary,
                task.status,
                task.error,
                task.request_message_id,
                task.report_message_id,
                task.created_at,
                task.updated_at,
                task.finished_at,
            ],
        )?;
        self.get_subagent_task(&task.id)?
            .ok_or_else(|| StorageError::Invalid("задача субагента не записалась".into()))
    }

    pub fn get_subagent_task(&self, id: &str) -> Result<Option<SubagentTask>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM subagent_tasks WHERE id = ?1",
                [id],
                subagent_task_from_row,
            )
            .optional()?)
    }

    pub fn list_subagent_tasks(&self, limit: i64) -> Result<Vec<SubagentTask>> {
        let limit = limit.clamp(1, 500);
        let mut stmt = self.conn.prepare(
            "SELECT * FROM subagent_tasks ORDER BY created_at DESC, rowid DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit], subagent_task_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn update_subagent_task_summary(&self, id: &str, summary: &str, now: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE subagent_tasks SET summary = ?1, updated_at = ?2 WHERE id = ?3",
            params![summary, now, id],
        )?;
        Ok(())
    }

    pub fn finish_subagent_task(
        &self,
        id: &str,
        status: &str,
        error: Option<&str>,
        report_message_id: Option<i64>,
        now: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE subagent_tasks
             SET status = ?1, error = ?2, report_message_id = ?3, updated_at = ?4, finished_at = ?4
             WHERE id = ?5",
            params![status, error, report_message_id, now, id],
        )?;
        Ok(())
    }

    /// Closes subagent tasks left `running` by a killed process.
    pub fn recover_interrupted_subagent_tasks(&self, now: &str) -> Result<usize> {
        let changed = self.conn.execute(
            "UPDATE subagent_tasks
             SET status = 'failed', error = ?1, updated_at = ?2, finished_at = ?2
             WHERE status = 'running'",
            params![INTERRUPTED_SUBAGENT_ERROR, now],
        )?;
        Ok(changed)
    }

    // ----- memory -----

    pub fn add_memory(&mut self, input: MemoryInput) -> Result<MemoryRecord> {
        let hash = sha256_hex(input.content.as_bytes());
        let now = now_iso8601();
        let tx = self.conn.transaction()?;
        let tombstoned: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM memory_tombstones WHERE content_hash = ?1)",
            [&hash],
            |row| row.get(0),
        )?;
        if tombstoned {
            return Err(StorageError::Invalid(
                "Запись уже удалена (tombstone), воскрешать её нельзя.".into(),
            ));
        }
        let existing: Option<i64> = tx
            .query_row(
                "SELECT id FROM memory WHERE content_hash = ?1
                 AND archived = 0 AND merged_into IS NULL ORDER BY id LIMIT 1",
                [&hash],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            tx.commit()?;
            return self
                .get_memory(id)?
                .ok_or_else(|| StorageError::Invalid("запись не найдена".into()));
        }
        let observed_at = input.observed_at.unwrap_or_else(|| now.clone());
        tx.execute(
            r#"INSERT INTO memory (
                scope, workspace_root, content, kind, tags, source, confidence,
                created_at, updated_at, pinned, content_hash, area, quote,
                quote_verified, importance, trust, acquisition, observed_at,
                valid_from, valid_to, claim_type, local_only
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1.0, ?7, ?7, ?8, ?9, ?10, ?11, 0, ?12,
                ?13, 'port', ?14, ?15, ?16, ?17, ?18)"#,
            params![
                input.scope,
                input.workspace_root,
                input.content,
                input.kind,
                input.tags,
                input.source,
                now,
                input.pinned as i64,
                hash,
                input.area,
                input.quote,
                input.importance,
                input.trust,
                observed_at,
                input.valid_from,
                input.valid_to,
                input.claim_type,
                input.local_only as i64,
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        self.get_memory(id)?
            .ok_or_else(|| StorageError::Invalid("запись памяти не создалась".into()))
    }

    pub fn get_memory(&self, id: i64) -> Result<Option<MemoryRecord>> {
        Ok(self
            .conn
            .query_row("SELECT * FROM memory WHERE id = ?1", [id], memory_from_row)
            .optional()?)
    }

    pub fn list_memories(&self, include_archived: bool) -> Result<Vec<MemoryRecord>> {
        let sql = if include_archived {
            "SELECT * FROM memory ORDER BY pinned DESC, id ASC"
        } else {
            "SELECT * FROM memory WHERE archived = 0 AND merged_into IS NULL ORDER BY pinned DESC, id ASC"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([], memory_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn update_memory(&mut self, record: &MemoryRecord) -> Result<MemoryRecord> {
        let hash = sha256_hex(record.content.as_bytes());
        self.conn.execute(
            r#"UPDATE memory SET
                scope = ?2, workspace_root = ?3, content = ?4, kind = ?5, tags = ?6,
                source = ?7, confidence = ?8, updated_at = ?9, pinned = ?10,
                content_hash = ?11, area = ?12, quote = ?13, quote_message_id = ?14,
                quote_verified = ?15, supersedes_id = ?16, importance = ?17,
                trust = ?18, local_only = ?19, observed_at = ?20, valid_from = ?21,
                valid_to = ?22, claim_type = ?23, subject = ?24,
                meaning_verified = ?25
             WHERE id = ?1"#,
            params![
                record.id,
                record.scope,
                record.workspace_root,
                record.content,
                record.kind,
                record.tags,
                record.source,
                record.confidence,
                now_iso8601(),
                record.pinned as i64,
                hash,
                record.area,
                record.quote,
                record.quote_message_id,
                record.quote_verified as i64,
                record.supersedes_id,
                record.importance,
                record.trust,
                record.local_only as i64,
                record.observed_at,
                record.valid_from,
                record.valid_to,
                record.claim_type,
                record.subject,
                record.meaning_verified as i64,
            ],
        )?;
        self.get_memory(record.id)?
            .ok_or_else(|| StorageError::Invalid("запись памяти не найдена".into()))
    }

    pub fn supersede_memory(
        &mut self,
        old_id: i64,
        mut replacement: MemoryInput,
    ) -> Result<MemoryRecord> {
        let old = self
            .get_memory(old_id)?
            .ok_or_else(|| StorageError::Invalid("заменяемая запись не найдена".into()))?;
        replacement.scope = old.scope;
        replacement.workspace_root = old.workspace_root;
        let now = now_iso8601();
        self.conn.execute(
            "UPDATE memory SET valid_to = ?1, archived = 1, updated_at = ?1 WHERE id = ?2",
            params![now, old_id],
        )?;
        // The old row stays in history but its vector must not keep answering searches.
        self.conn.execute(
            "DELETE FROM embeddings WHERE ref_kind = 'memory' AND ref_id = ?1",
            [old_id.to_string()],
        )?;
        let new = self.add_memory(replacement)?;
        self.conn.execute(
            "UPDATE memory SET supersedes_id = ?1, updated_at = ?2 WHERE id = ?3",
            params![old_id, now, new.id],
        )?;
        let _ = self.conn.execute(
            "INSERT OR IGNORE INTO memory_links (from_id, to_id, relation, created_at)
             VALUES (?1, ?2, 'supersedes', ?3)",
            params![new.id, old_id, now],
        );
        self.get_memory(new.id)?
            .ok_or_else(|| StorageError::Invalid("новая запись не найдена".into()))
    }

    /// Consolidates several active records into one new row. Sources stay readable
    /// through history=true: archived + valid_to + merged_into point at the summary.
    pub fn merge_memory_sources(
        &mut self,
        ids: &[i64],
        mut replacement: MemoryInput,
    ) -> Result<(MemoryRecord, Vec<i64>)> {
        let ids: Vec<i64> = ids.iter().copied().collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        if ids.len() < 2 {
            return Err(StorageError::Invalid(
                "supersedes_id: для слияния нужны минимум два разных id.".into(),
            ));
        }
        let mut sources = Vec::with_capacity(ids.len());
        for id in &ids {
            let record = self
                .get_memory(*id)?
                .ok_or_else(|| StorageError::Invalid(format!("запись #{id} не найдена")))?;
            if record.archived || record.merged_into.is_some() {
                return Err(StorageError::Invalid(format!(
                    "запись #{id} уже архивная или слитая"
                )));
            }
            sources.push(record);
        }
        let first = &sources[0];
        if sources.iter().any(|record| {
            record.scope != first.scope || record.workspace_root != first.workspace_root
        }) {
            return Err(StorageError::Invalid(
                "Источники для слияния должны быть одной области.".into(),
            ));
        }
        replacement.scope = first.scope.clone();
        replacement.workspace_root = first.workspace_root.clone();
        replacement.pinned = replacement.pinned || sources.iter().any(|record| record.pinned);
        replacement.importance = replacement
            .importance
            .max(sources.iter().map(|record| record.importance).max().unwrap_or(1));

        let new = self.add_memory(replacement)?;
        if ids.contains(&new.id) {
            return Err(StorageError::Invalid(
                "Сводка совпала с одной из исходных записей; слияние отменено.".into(),
            ));
        }
        let now = now_iso8601();
        for id in &ids {
            self.conn.execute(
                "UPDATE memory SET merged_into = ?1, archived = 1, valid_to = ?2, updated_at = ?2 WHERE id = ?3",
                params![new.id, now, id],
            )?;
            self.conn.execute(
                "DELETE FROM embeddings WHERE ref_kind = 'memory' AND ref_id = ?1",
                [id.to_string()],
            )?;
            let _ = self.conn.execute(
                "INSERT OR IGNORE INTO memory_links (from_id, to_id, relation, created_at)
                 VALUES (?1, ?2, 'supersedes', ?3)",
                params![new.id, id, now],
            );
        }
        self.conn.execute(
            "UPDATE memory SET supersedes_id = ?1, updated_at = ?2 WHERE id = ?3",
            params![ids[0], now, new.id],
        )?;
        let record = self
            .get_memory(new.id)?
            .ok_or_else(|| StorageError::Invalid("новая запись не найдена".into()))?;
        Ok((record, ids))
    }

    /// Hides a record from search and prompt without deleting history or adding a
    /// tombstone. Used by memory_forget mode=avoid.
    pub fn avoid_memory(&mut self, id: i64, reason: Option<&str>) -> Result<bool> {
        let now = now_iso8601();
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "UPDATE memory SET archived = 1, trust = 'stale', updated_at = ?1 WHERE id = ?2",
            params![now, id],
        )?;
        if changed > 0 {
            tx.execute(
                "INSERT INTO memory_events (memory_id, kind, request_id, at, reason)
                 VALUES (?1, 'feedback_incorrect', NULL, ?2, ?3)",
                params![id, now, reason],
            )?;
            tx.execute(
                "DELETE FROM embeddings WHERE ref_kind = 'memory' AND ref_id = ?1",
                [id.to_string()],
            )?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn merge_memories(&self, from_id: i64, into_id: i64) -> Result<()> {
        if self.get_memory(from_id)?.is_none() || self.get_memory(into_id)?.is_none() {
            return Err(StorageError::Invalid("запись для слияния не найдена".into()));
        }
        let now = now_iso8601();
        self.conn.execute(
            "UPDATE memory SET merged_into = ?1, archived = 1, updated_at = ?2 WHERE id = ?3",
            params![into_id, now, from_id],
        )?;
        Ok(())
    }

    pub fn delete_memory(&mut self, id: i64, reason: Option<&str>) -> Result<()> {
        let Some(record) = self.get_memory(id)? else {
            return Ok(());
        };
        let hash = record
            .content_hash
            .clone()
            .unwrap_or_else(|| sha256_hex(record.content.as_bytes()));
        let tx = self.conn.transaction()?;
        tx.execute(
            r#"INSERT INTO memory_tombstones (
                content_hash, scope, workspace_root, reason, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5)"#,
            params![
                hash,
                record.scope,
                record.workspace_root,
                reason,
                now_iso8601(),
            ],
        )?;
        // merged_into is a real FK to memory(id): detach incoming links first,
        // otherwise deleting a merged target fails the constraint.
        tx.execute(
            "UPDATE memory SET merged_into = NULL WHERE merged_into = ?1",
            [id],
        )?;
        tx.execute(
            "DELETE FROM embeddings WHERE ref_kind = 'memory' AND ref_id = ?1",
            [id.to_string()],
        )?;
        tx.execute("DELETE FROM memory WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn search_memory_fts(&self, query: &str, limit: i64) -> Result<Vec<MemoryRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT m.* FROM memory_fts f JOIN memory m ON m.id = f.rowid
             WHERE memory_fts MATCH ?1 ORDER BY m.id LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![query, limit], memory_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    // ----- secrets (never log values; list returns masks) -----

    pub fn save_secret(&self, alias: &str, value: &str, note: Option<&str>) -> Result<()> {
        let now = now_iso8601();
        self.conn.execute(
            r#"INSERT INTO secrets (alias, value, note, created_at, updated_at)
                VALUES (?1, ?2, ?3, ?4, ?4)
                ON CONFLICT(alias) DO UPDATE SET
                    value = excluded.value, note = excluded.note,
                    updated_at = excluded.updated_at"#,
            params![alias, value, note, now],
        )?;
        Ok(())
    }

    pub fn list_secrets_masked(&self) -> Result<Vec<SecretMasked>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, alias, length(value), note, created_at, updated_at
             FROM secrets ORDER BY alias COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], |row| {
            let length: i64 = row.get(2)?;
            let masked = if length > 8 {
                format!("•••••••• ({length})")
            } else {
                "••••••••".into()
            };
            Ok(SecretMasked {
                id: row.get(0)?,
                alias: row.get(1)?,
                masked,
                note: row.get(3)?,
                created_at: row.get(4)?,
                updated_at: row.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_secret(&self, alias: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM secrets WHERE alias = ?1 COLLATE NOCASE",
                [alias],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn delete_secret(&self, alias: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM secrets WHERE alias = ?1 COLLATE NOCASE",
            [alias],
        )?;
        Ok(())
    }

    // ----- schedules -----

    pub fn add_schedule(
        &self,
        title: &str,
        prompt: &str,
        interval_minutes: i64,
        next_run_at: &str,
    ) -> Result<Schedule> {
        self.add_schedule_full(ScheduleInput {
            title: title.to_string(),
            prompt: prompt.to_string(),
            interval_minutes,
            next_run_at: next_run_at.to_string(),
            fires_at: None,
            kind: "action".into(),
            workspace: None,
            missed_policy: "skip".into(),
        })
    }

    pub fn add_schedule_full(&self, input: ScheduleInput) -> Result<Schedule> {
        self.conn.execute(
            "INSERT INTO schedules (title, prompt, interval_minutes, next_run_at, enabled,
                fires_at, kind, workspace, missed_policy)
             VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7, ?8)",
            params![
                input.title,
                input.prompt,
                input.interval_minutes,
                input.next_run_at,
                input.fires_at,
                input.kind,
                input.workspace,
                input.missed_policy,
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        self.get_schedule(id)?
            .ok_or_else(|| StorageError::Invalid("расписание не создалось".into()))
    }

    pub fn set_schedule_enabled(&self, id: i64, enabled: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE schedules SET enabled = ?1 WHERE id = ?2",
            params![if enabled { 1 } else { 0 }, id],
        )?;
        Ok(())
    }

    pub fn due_schedules(&self, now: &str) -> Result<Vec<Schedule>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, title, prompt, interval_minutes, last_run_at, next_run_at,
             enabled, last_result, fires_at, kind, workspace, missed_policy
             FROM schedules
             WHERE enabled = 1
               AND (
                 (fires_at IS NOT NULL AND fires_at <> '' AND fires_at <= ?1)
                 OR ((fires_at IS NULL OR fires_at = '') AND next_run_at <= ?1)
               )
             ORDER BY next_run_at, id",
        )?;
        let rows = stmt.query_map([now], schedule_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn claim_enqueued_occurrences(&mut self, now: &str, limit: usize) -> Result<Vec<ScheduleOccurrence>> {
        let tx = self.conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut rows = {
            let mut stmt = tx.prepare(
                "SELECT id, schedule_id, due_at, status, kind, title, prompt, workspace,
                        task_id, result, claimed_at, finished_at
                 FROM schedule_occurrences
                 WHERE status = 'enqueued'
                 ORDER BY due_at, id
                 LIMIT ?1",
            )?;
            let mapped = stmt.query_map([limit as i64], occurrence_from_row)?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for row in &mut rows {
            tx.execute(
                "UPDATE schedule_occurrences SET status = 'running', claimed_at = ?1
                 WHERE id = ?2 AND status = 'enqueued'",
                params![now, row.id],
            )?;
            row.status = "running".into();
            row.claimed_at = Some(now.to_string());
        }
        tx.commit()?;
        Ok(rows)
    }

    pub fn enqueue_schedule_occurrence(
        &mut self,
        task: &Schedule,
        now: &str,
    ) -> Result<Option<ScheduleOccurrence>> {
        let now_epoch = parse_iso8601(now).unwrap_or_else(now_epoch_seconds);
        let due_reference = task
            .fires_at
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&task.next_run_at);
        let due_epoch = parse_iso8601(due_reference).unwrap_or(now_epoch);
        let late = now_epoch - due_epoch;
        let missed = task.is_one_shot() && late > 10 * 60;
        let status = if missed { "missed" } else { "enqueued" };
        let result = missed.then(|| "Пропущено, пока приложение не работало".to_string());
        let occurrence = ScheduleOccurrence {
            id: uuid_like(),
            schedule_id: task.id,
            due_at: due_reference.to_string(),
            status: status.into(),
            kind: task.kind.clone(),
            title: task.title.clone(),
            prompt: task.prompt.clone(),
            workspace: task.workspace.clone(),
            task_id: None,
            result: result.clone(),
            claimed_at: (!missed).then(|| now.to_string()),
            finished_at: missed.then(|| now.to_string()),
        };
        let tx = self.conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO schedule_occurrences (id, schedule_id, due_at, status,
                kind, title, prompt, workspace, claimed_at, finished_at, result)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                occurrence.id,
                occurrence.schedule_id,
                occurrence.due_at,
                occurrence.status,
                occurrence.kind,
                occurrence.title,
                occurrence.prompt,
                occurrence.workspace,
                occurrence.claimed_at,
                occurrence.finished_at,
                occurrence.result,
            ],
        )?;
        if inserted > 0 && missed {
            tx.execute(
                "UPDATE schedules SET enabled = 0, last_run_at = ?1, last_result = 'missed'
                 WHERE id = ?2",
                params![now, task.id],
            )?;
        }
        tx.commit()?;
        Ok((inserted > 0).then_some(occurrence))
    }

    pub fn mark_occurrence_running(&self, id: &str, now: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE schedule_occurrences
             SET status = 'running', claimed_at = ?1, finished_at = NULL
             WHERE id = ?2",
            params![now, id],
        )?;
        Ok(())
    }

    pub fn set_occurrence_task(&self, id: &str, task_id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE schedule_occurrences SET task_id = ?1 WHERE id = ?2",
            params![task_id, id],
        )?;
        Ok(())
    }

    pub fn finish_occurrence(
        &self,
        id: &str,
        status: &str,
        task_id: Option<&str>,
        result: Option<&str>,
        now: &str,
    ) -> Result<()> {
        let trimmed: Option<String> = result.map(|text| text.chars().take(500).collect());
        self.conn.execute(
            "UPDATE schedule_occurrences
             SET status = ?1, task_id = ?2, result = ?3, finished_at = ?4
             WHERE id = ?5",
            params![status, task_id, trimmed, now, id],
        )?;
        Ok(())
    }

    pub fn list_occurrences(
        &self,
        status: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ScheduleOccurrence>> {
        let limit = limit.clamp(1, 500) as i64;
        if let Some(status) = status {
            let mut stmt = self.conn.prepare(
                "SELECT id, schedule_id, due_at, status, kind, title, prompt, workspace,
                        task_id, result, claimed_at, finished_at
                 FROM schedule_occurrences WHERE status = ?1
                 ORDER BY due_at DESC, id DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![status, limit], occurrence_from_row)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT id, schedule_id, due_at, status, kind, title, prompt, workspace,
                        task_id, result, claimed_at, finished_at
                 FROM schedule_occurrences
                 ORDER BY due_at DESC, id DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map([limit], occurrence_from_row)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        }
    }

    pub fn schedule_next(&self, task: &Schedule, now: &str) -> Result<()> {
        if task.is_one_shot() {
            self.conn.execute(
                "UPDATE schedules SET enabled = 0, last_run_at = ?1, last_result = 'enqueued'
                 WHERE id = ?2",
                params![now, task.id],
            )?;
            return Ok(());
        }
        let now_epoch = parse_iso8601(now).unwrap_or_else(now_epoch_seconds);
        let next = iso8601_from_epoch(now_epoch + task.interval_minutes.max(1) * 60);
        self.conn.execute(
            "UPDATE schedules
             SET last_run_at = ?1, next_run_at = ?2, last_result = 'enqueued', fires_at = NULL
             WHERE id = ?3",
            params![now, next, task.id],
        )?;
        Ok(())
    }

    pub fn get_schedule(&self, id: i64) -> Result<Option<Schedule>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, title, prompt, interval_minutes, last_run_at, next_run_at,
                 enabled, last_result, fires_at, kind, workspace, missed_policy
                 FROM schedules WHERE id = ?1",
                [id],
                schedule_from_row,
            )
            .optional()?)
    }

    pub fn list_schedules(&self) -> Result<Vec<Schedule>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, title, prompt, interval_minutes, last_run_at, next_run_at,
             enabled, last_result, fires_at, kind, workspace, missed_policy
             FROM schedules ORDER BY id",
        )?;
        let rows = stmt.query_map([], schedule_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn remove_schedule(&self, id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM schedules WHERE id = ?1", [id])?;
        Ok(())
    }

    // ----- artifacts / file_versions / trash -----

    pub fn add_artifact(&self, artifact: Artifact) -> Result<Artifact> {
        self.conn.execute(
            r#"INSERT INTO artifacts (
                id, sha256, name, mime, bytes, scope, workspace_root, source,
                stored_path, created_at, deleted_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)"#,
            params![
                artifact.id,
                artifact.sha256,
                artifact.name,
                artifact.mime,
                artifact.bytes,
                artifact.scope,
                artifact.workspace_root,
                artifact.source,
                artifact.stored_path,
                artifact.created_at,
                artifact.deleted_at,
            ],
        )?;
        self.get_artifact(&artifact.id)?
            .ok_or_else(|| StorageError::Invalid("артефакт не записался".into()))
    }

    pub fn get_artifact(&self, id: &str) -> Result<Option<Artifact>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, sha256, name, mime, bytes, scope, workspace_root, source,
                 stored_path, created_at, deleted_at FROM artifacts WHERE id = ?1",
                [id],
                artifact_from_row,
            )
            .optional()?)
    }

    pub fn list_artifacts(&self) -> Result<Vec<Artifact>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, sha256, name, mime, bytes, scope, workspace_root, source,
             stored_path, created_at, deleted_at FROM artifacts ORDER BY created_at, id",
        )?;
        let rows = stmt.query_map([], artifact_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn soft_delete_artifact(&self, id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE artifacts SET deleted_at = ?1 WHERE id = ?2",
            params![now_iso8601(), id],
        )?;
        Ok(())
    }

    pub fn add_file_version(&self, path: &str, stored_at: &str) -> Result<FileVersion> {
        let now = now_iso8601();
        self.conn.execute(
            "INSERT INTO file_versions (path, stored_at, created_at) VALUES (?1, ?2, ?3)",
            params![path, stored_at, now],
        )?;
        let id = self.conn.last_insert_rowid();
        Ok(FileVersion {
            id,
            path: path.into(),
            stored_at: stored_at.into(),
            created_at: now,
            content_hash: None,
        })
    }

    pub fn list_file_versions(&self, path: &str) -> Result<Vec<FileVersion>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, path, stored_at, created_at, content_hash FROM file_versions
             WHERE path = ?1 ORDER BY id DESC",
        )?;
        let rows = stmt.query_map([path], |row| {
            Ok(FileVersion {
                id: row.get(0)?,
                path: row.get(1)?,
                stored_at: row.get(2)?,
                created_at: row.get(3)?,
                content_hash: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Deletes file_versions rows older than `days` (except the latest row per path
    /// when `keep_latest_per_path` is set) and removes missing-file orphans. Files
    /// are removed before their rows; a failing file is skipped, not fatal.
    pub fn prune_file_versions(&self, days: i64, keep_latest_per_path: bool) -> Result<PruneReport> {
        let versions_dir = self.path.as_ref().and_then(|path| {
            let db_dir = path.parent()?;
            let data_dir = if db_dir.file_name().and_then(|name| name.to_str()) == Some("database") {
                db_dir.parent()?
            } else {
                db_dir
            };
            Some(data_dir.join("versions"))
        });
        self.prune_file_versions_in(versions_dir.as_deref(), days, keep_latest_per_path)
    }

    pub fn prune_file_versions_in(
        &self,
        versions_dir: Option<&Path>,
        days: i64,
        keep_latest_per_path: bool,
    ) -> Result<PruneReport> {
        let cutoff_epoch = now_epoch_seconds() - days.max(0) * 86_400;
        let mut report = PruneReport::default();
        let mut stmt = self.conn.prepare(
            "SELECT id, path, stored_at, created_at, content_hash
             FROM file_versions ORDER BY path, id DESC",
        )?;
        let rows: Vec<FileVersion> = stmt
            .query_map([], |row| {
                Ok(FileVersion {
                    id: row.get(0)?,
                    path: row.get(1)?,
                    stored_at: row.get(2)?,
                    created_at: row.get(3)?,
                    content_hash: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        self.prune_version_rows(&rows, versions_dir, cutoff_epoch, keep_latest_per_path, &mut report);
        if let Some(dir) = versions_dir {
            self.prune_orphan_version_files(dir, cutoff_epoch, &mut report);
        }
        Ok(report)
    }

    /// Per-path prune used right after snapshot_file: cheap indexed query, keeps
    /// the newest version of this path regardless of age.
    pub fn prune_file_versions_for_path(
        &self,
        path: &str,
        versions_dir: Option<&Path>,
        days: i64,
    ) -> Result<PruneReport> {
        let cutoff_epoch = now_epoch_seconds() - days.max(0) * 86_400;
        let rows = self.list_file_versions(path)?;
        let mut report = PruneReport::default();
        self.prune_version_rows(&rows, versions_dir, cutoff_epoch, true, &mut report);
        Ok(report)
    }

    fn prune_version_rows(
        &self,
        rows: &[FileVersion],
        versions_dir: Option<&Path>,
        cutoff_epoch: i64,
        keep_latest_per_path: bool,
        report: &mut PruneReport,
    ) {
        let mut latest_per_path: HashMap<&str, i64> = HashMap::new();
        for row in rows {
            latest_per_path
                .entry(row.path.as_str())
                .and_modify(|latest| *latest = (*latest).max(row.id))
                .or_insert(row.id);
        }
        for row in rows {
            let is_latest = keep_latest_per_path
                && latest_per_path.get(row.path.as_str()).copied() == Some(row.id);
            let stale = parse_iso8601(&row.created_at)
                .map(|created| created < cutoff_epoch)
                .unwrap_or(false);
            let file_path = resolve_version_file(versions_dir, &row.path, row);
            let file_missing = file_path.as_ref().map(|path| !path.is_file()).unwrap_or(true);
            if !file_missing && !stale {
                continue;
            }
            if !file_missing && stale && is_latest {
                continue;
            }
            if let Some(file_path) = file_path
                && file_path.is_file()
            {
                match std::fs::remove_file(&file_path) {
                    Ok(()) => report.files_deleted += 1,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        eprintln!("file_versions prune: не удалось удалить {}: {error}", file_path.display());
                        report.errors += 1;
                        continue;
                    }
                }
            }
            match self.conn.execute("DELETE FROM file_versions WHERE id = ?1", [row.id]) {
                Ok(_) => report.rows_deleted += 1,
                Err(error) => {
                    eprintln!("file_versions prune: не удалось удалить строку #{}: {error}", row.id);
                    report.errors += 1;
                }
            }
        }
    }

    fn prune_orphan_version_files(&self, dir: &Path, cutoff_epoch: i64, report: &mut PruneReport) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        let mut stmt = match self.conn.prepare("SELECT stored_at FROM file_versions") {
            Ok(stmt) => stmt,
            Err(error) => {
                eprintln!("file_versions prune: не удалось прочитать строки: {error}");
                report.errors += 1;
                return;
            }
        };
        let referenced: HashSet<String> = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default();
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(metadata) = entry.metadata() else { continue };
            if !metadata.is_file() {
                continue;
            }
            if referenced.contains(&path.to_string_lossy().into_owned()) {
                continue;
            }
            let mtime = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_secs() as i64)
                .unwrap_or(0);
            if mtime >= cutoff_epoch {
                continue;
            }
            match std::fs::remove_file(&path) {
                Ok(()) => report.files_deleted += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    eprintln!("file_versions prune: не удалось удалить сироту {}: {error}", path.display());
                    report.errors += 1;
                }
            }
        }
    }

    pub fn add_trash(&self, original_path: &str, stored_path: &str) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO trash (original_path, stored_path, created_at) VALUES (?1, ?2, ?3)",
            params![original_path, stored_path, now_iso8601()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn restore_trash(&self, id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE trash SET restored = 1 WHERE id = ?1",
            [id],
        )?;
        Ok(())
    }

    // ----- operations / actions -----

    pub fn claim_operation(
        &self,
        tool: &str,
        args_hash: &str,
        operation_id: &str,
        workspace: Option<&str>,
        target: Option<&str>,
    ) -> Result<Operation> {
        self.conn.execute(
            r#"INSERT INTO operations (
                tool, args_hash, claimed_at, outcome, state, operation_id,
                workspace, target, hash_version
            ) VALUES (?1, ?2, ?3, 'done', 'running', ?4, ?5, ?6, 1)"#,
            params![
                tool,
                args_hash,
                now_iso8601(),
                operation_id,
                workspace,
                target,
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        self.get_operation(id)?
            .ok_or_else(|| StorageError::Invalid("операция не создалась".into()))
    }

    pub fn find_active_operation(&self, tool: &str, args_hash: &str) -> Result<Option<Operation>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, tool, args_hash, claimed_at, outcome, state, operation_id,
                        workspace, target, hash_version, finished_at, note
                 FROM operations
                 WHERE tool = ?1 AND args_hash = ?2
                   AND state IN ('prepared', 'running', 'unknown')
                 ORDER BY id DESC LIMIT 1",
                params![tool, args_hash],
                operation_from_row,
            )
            .optional()?)
    }

    pub fn get_operation(&self, id: i64) -> Result<Option<Operation>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, tool, args_hash, claimed_at, outcome, state, operation_id,
                 workspace, target, hash_version, finished_at, note
                 FROM operations WHERE id = ?1",
                [id],
                operation_from_row,
            )
            .optional()?)
    }

    pub fn finish_operation(&self, id: i64, state: &str, outcome: &str, note: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE operations SET state = ?1, outcome = ?2, note = ?3, finished_at = ?4 WHERE id = ?5",
            params![state, outcome, note, now_iso8601(), id],
        )?;
        Ok(())
    }

    pub fn list_operations(&self, limit: i64) -> Result<Vec<Operation>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, tool, args_hash, claimed_at, outcome, state, operation_id,
             workspace, target, hash_version, finished_at, note
             FROM operations ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit], operation_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn record_action(&self, action: NewAction) -> Result<Action> {
        let now = now_iso8601();
        self.conn.execute(
            r#"INSERT INTO actions (
                session_id, message_id, step, at, tool, args_summary, outcome,
                model, prompt_tokens, completion_tokens, cost_usd, because_kind,
                because_quote, error, kind
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)"#,
            params![
                action.session_id,
                action.message_id,
                action.step,
                now,
                action.tool,
                action.args_summary,
                action.outcome,
                action.model,
                action.prompt_tokens,
                action.completion_tokens,
                action.cost_usd,
                action.because_kind,
                action.because_quote,
                action.error,
                action.kind,
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        self.get_action(id)?
            .ok_or_else(|| StorageError::Invalid("запись аудита не создалась".into()))
    }

    pub fn get_action(&self, id: i64) -> Result<Option<Action>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, session_id, message_id, step, at, tool, args_summary, outcome,
                 model, prompt_tokens, completion_tokens, cost_usd, because_kind,
                 because_quote, error, kind FROM actions WHERE id = ?1",
                [id],
                action_from_row,
            )
            .optional()?)
    }

    pub fn list_actions(&self, limit: i64) -> Result<Vec<Action>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, session_id, message_id, step, at, tool, args_summary, outcome,
             model, prompt_tokens, completion_tokens, cost_usd, because_kind,
             because_quote, error, kind FROM actions ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit], action_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn save_knowledge_observation(
        &self,
        query: Option<&str>,
        kind: &str,
        statement: &str,
        url: &str,
        final_url: Option<&str>,
        title: Option<&str>,
        published_at: Option<&str>,
        quote: Option<&str>,
        text_hash: &str,
        scope: &str,
        workspace_root: Option<&str>,
    ) -> Result<String> {
        let existing: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM knowledge_observations WHERE url = ?1 AND text_hash = ?2
                 ORDER BY created_at DESC LIMIT 1",
                params![url, text_hash],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            return Ok(id);
        }
        let previous: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM knowledge_observations WHERE url = ?1
                 ORDER BY created_at DESC LIMIT 1",
                [url],
                |row| row.get(0),
            )
            .optional()?;
        let ttl_seconds: i64 = match kind {
            "price" => 6 * 3_600,
            "api" => 7 * 86_400,
            "version" => 30 * 86_400,
            "event" => 24 * 3_600,
            _ => 30 * 86_400,
        };
        let id = uuid_like();
        let now = now_iso8601();
        self.conn.execute(
            r#"INSERT INTO knowledge_observations (id, query, kind, statement, url,
                final_url, title, retrieved_at, published_at, quote, text_hash,
                scope, workspace_root, ttl_seconds, revision_of, created_at)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)"#,
            params![
                id,
                query,
                kind,
                statement,
                url,
                final_url,
                title,
                now,
                published_at,
                quote,
                text_hash,
                scope,
                workspace_root,
                ttl_seconds,
                previous,
                now,
            ],
        )?;
        Ok(id)
    }

    // ----- tasks / todos / grants -----

    pub fn save_task(&mut self, task: Task) -> Result<Task> {
        let tx = self.conn.transaction()?;
        tx.execute(
            r#"INSERT INTO tasks (
                id, goal, constraints_json, workspace, status, last_step, waiting_for,
                next_step, checkpoint, run_id, evidence, created_at, updated_at,
                criteria_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
            ON CONFLICT(id) DO UPDATE SET
                goal = excluded.goal, constraints_json = excluded.constraints_json,
                workspace = excluded.workspace, status = excluded.status,
                last_step = excluded.last_step, waiting_for = excluded.waiting_for,
                next_step = excluded.next_step, checkpoint = excluded.checkpoint,
                run_id = excluded.run_id, evidence = excluded.evidence,
                updated_at = excluded.updated_at, criteria_json = excluded.criteria_json"#,
            params![
                task.id,
                task.goal,
                task.constraints_json,
                task.workspace,
                task.status,
                task.last_step,
                task.waiting_for,
                task.next_step,
                task.checkpoint,
                task.run_id,
                task.evidence,
                task.created_at,
                task.updated_at,
                task.criteria_json,
            ],
        )?;
        tx.commit()?;
        self.get_task(&task.id)?
            .ok_or_else(|| StorageError::Invalid("задача не сохранилась".into()))
    }

    pub fn get_task(&self, id: &str) -> Result<Option<Task>> {
        Ok(self
            .conn
            .query_row("SELECT * FROM tasks WHERE id = ?1", [id], task_from_row)
            .optional()?)
    }

    pub fn list_tasks(&self) -> Result<Vec<Task>> {
        let mut stmt = self.conn.prepare("SELECT * FROM tasks ORDER BY updated_at DESC, id")?;
        let rows = stmt.query_map([], task_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn set_todo(&self, payload: &str) -> Result<Todo> {
        let now = now_iso8601();
        self.conn.execute(
            "INSERT INTO todos (id, payload, updated_at) VALUES (1, ?1, ?2)
             ON CONFLICT(id) DO UPDATE SET payload = excluded.payload, updated_at = excluded.updated_at",
            params![payload, now],
        )?;
        self.get_todo()?
            .ok_or_else(|| StorageError::Invalid("todo не сохранился".into()))
    }

    pub fn get_todo(&self) -> Result<Option<Todo>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, payload, updated_at FROM todos WHERE id = 1",
                [],
                |row| {
                    Ok(Todo {
                        id: row.get(0)?,
                        payload: row.get(1)?,
                        updated_at: row.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn add_grant(&self, grant: Grant) -> Result<Grant> {
        self.conn.execute(
            r#"INSERT INTO grants (
                approval_id, task_id, tool, action, target, workspace, args_hash,
                scope, source, created_at, expires_at, used_at, revoked_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)"#,
            params![
                grant.approval_id,
                grant.task_id,
                grant.tool,
                grant.action,
                grant.target,
                grant.workspace,
                grant.args_hash,
                grant.scope,
                grant.source,
                grant.created_at,
                grant.expires_at,
                grant.used_at,
                grant.revoked_at,
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        self.get_grant(id)?
            .ok_or_else(|| StorageError::Invalid("грант не создался".into()))
    }

    pub fn get_grant(&self, id: i64) -> Result<Option<Grant>> {
        Ok(self
            .conn
            .query_row("SELECT * FROM grants WHERE id = ?1", [id], grant_from_row)
            .optional()?)
    }

    pub fn list_grants(&self) -> Result<Vec<Grant>> {
        let mut stmt = self.conn.prepare("SELECT * FROM grants ORDER BY id DESC")?;
        let rows = stmt.query_map([], grant_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn revoke_grant(&self, id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE grants SET revoked_at = ?1 WHERE id = ?2",
            params![now_iso8601(), id],
        )?;
        Ok(())
    }

    pub fn mark_grant_used(&self, id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE grants SET used_at = ?1 WHERE id = ?2",
            params![now_iso8601(), id],
        )?;
        Ok(())
    }

    // ----- read-only checks -----

    pub fn table_rows(&self, table: &str) -> Result<i64> {
        let allowed = [
            "messages",
            "memory",
            "embeddings",
            "operations",
            "actions",
            "tasks",
            "file_versions",
            "artifacts",
            "secrets",
            "schedules",
            "providers",
            "memory_events",
            "memory_links",
            "memory_tombstones",
            "app_state",
        ];
        if !allowed.contains(&table) {
            return Err(StorageError::Invalid(format!("неизвестная таблица: {table}")));
        }
        Ok(self
            .conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get(0))?)
    }
}

// ---------- helper structs ----------

#[derive(Debug, Clone)]
pub struct NewAction {
    pub session_id: String,
    pub message_id: String,
    pub step: i64,
    pub tool: String,
    pub args_summary: String,
    pub outcome: String,
    pub model: String,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cost_usd: f64,
    pub because_kind: String,
    pub because_quote: String,
    pub error: Option<String>,
    pub kind: String,
}

impl NewAction {
    pub fn tool(session_id: &str, message_id: &str, tool: &str) -> Self {
        Self {
            session_id: session_id.into(),
            message_id: message_id.into(),
            step: 0,
            tool: tool.into(),
            args_summary: String::new(),
            outcome: "done".into(),
            model: String::new(),
            prompt_tokens: 0,
            completion_tokens: 0,
            cost_usd: 0.0,
            because_kind: "message".into(),
            because_quote: String::new(),
            error: None,
            kind: "tool".into(),
        }
    }
}

fn schedule_from_row(row: &Row<'_>) -> rusqlite::Result<Schedule> {
    Ok(Schedule {
        id: row.get(0)?,
        title: row.get(1)?,
        prompt: row.get(2)?,
        interval_minutes: row.get(3)?,
        last_run_at: row.get(4)?,
        next_run_at: row.get(5)?,
        enabled: row.get::<_, i64>(6)? != 0,
        last_result: row.get(7)?,
        fires_at: row.get(8)?,
        kind: row.get(9)?,
        workspace: row.get(10)?,
        missed_policy: row.get(11)?,
    })
}

fn occurrence_from_row(row: &Row<'_>) -> rusqlite::Result<ScheduleOccurrence> {
    Ok(ScheduleOccurrence {
        id: row.get("id")?,
        schedule_id: row.get("schedule_id")?,
        due_at: row.get("due_at")?,
        status: row.get("status")?,
        kind: row.get("kind")?,
        title: row.get("title")?,
        prompt: row.get("prompt")?,
        workspace: row.get("workspace")?,
        task_id: row.get("task_id")?,
        result: row.get("result")?,
        claimed_at: row.get("claimed_at")?,
        finished_at: row.get("finished_at")?,
    })
}

fn artifact_from_row(row: &Row<'_>) -> rusqlite::Result<Artifact> {
    Ok(Artifact {
        id: row.get(0)?,
        sha256: row.get(1)?,
        name: row.get(2)?,
        mime: row.get(3)?,
        bytes: row.get(4)?,
        scope: row.get(5)?,
        workspace_root: row.get(6)?,
        source: row.get(7)?,
        stored_path: row.get(8)?,
        created_at: row.get(9)?,
        deleted_at: row.get(10)?,
    })
}

fn operation_from_row(row: &Row<'_>) -> rusqlite::Result<Operation> {
    Ok(Operation {
        id: row.get(0)?,
        tool: row.get(1)?,
        args_hash: row.get(2)?,
        claimed_at: row.get(3)?,
        outcome: row.get(4)?,
        state: row.get(5)?,
        operation_id: row.get(6)?,
        workspace: row.get(7)?,
        target: row.get(8)?,
        hash_version: row.get(9)?,
        finished_at: row.get(10)?,
        note: row.get(11)?,
    })
}

fn action_from_row(row: &Row<'_>) -> rusqlite::Result<Action> {
    Ok(Action {
        id: row.get(0)?,
        session_id: row.get(1)?,
        message_id: row.get(2)?,
        step: row.get(3)?,
        at: row.get(4)?,
        tool: row.get(5)?,
        args_summary: row.get(6)?,
        outcome: row.get(7)?,
        model: row.get(8)?,
        prompt_tokens: row.get(9)?,
        completion_tokens: row.get(10)?,
        cost_usd: row.get(11)?,
        because_kind: row.get(12)?,
        because_quote: row.get(13)?,
        error: row.get(14)?,
        kind: row.get(15)?,
    })
}

fn task_from_row(row: &Row<'_>) -> rusqlite::Result<Task> {
    Ok(Task {
        id: row.get("id")?,
        goal: row.get("goal")?,
        constraints_json: row.get("constraints_json")?,
        workspace: row.get("workspace")?,
        status: row.get("status")?,
        last_step: row.get("last_step")?,
        waiting_for: row.get("waiting_for")?,
        next_step: row.get("next_step")?,
        checkpoint: row.get("checkpoint")?,
        run_id: row.get("run_id")?,
        evidence: row.get("evidence")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        criteria_json: row.get("criteria_json")?,
    })
}

fn grant_from_row(row: &Row<'_>) -> rusqlite::Result<Grant> {
    Ok(Grant {
        id: row.get("id")?,
        approval_id: row.get("approval_id")?,
        task_id: row.get("task_id")?,
        tool: row.get("tool")?,
        action: row.get("action")?,
        target: row.get("target")?,
        workspace: row.get("workspace")?,
        args_hash: row.get("args_hash")?,
        scope: row.get("scope")?,
        source: row.get("source")?,
        created_at: row.get("created_at")?,
        expires_at: row.get("expires_at")?,
        used_at: row.get("used_at")?,
        revoked_at: row.get("revoked_at")?,
    })
}

pub(crate) fn uuid_like() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mixed = now ^ ((count as u128) << 64) ^ ((std::process::id() as u128) << 32);
    let hex = format!("{mixed:032x}");
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}
