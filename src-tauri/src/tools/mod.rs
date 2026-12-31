//! 88-tool catalog (exact schemas generated from ToolDefinitions.swift) and the
//! registry/dispatcher. Core file, shell, git, memory, secret, schedule, skill and
//! platform tools run on the shared schema; OS-specific ones go through PlatformOps.

pub mod browser_cdp;
pub mod catalog;
pub mod macro_lang;
pub mod portable;
pub mod workspace_index;

use crate::audit;
use crate::context::ToolSchema;
use crate::embeddings::{Embedder, EmbeddingsService};
use crate::llm::ToolCall;
use crate::memory::{MemoryService, SearchFilter};
use crate::platform;
use crate::storage::repo::{
    resolve_version_file, FileVersion, MemoryInput, NewAction, ScheduleInput,
};
use crate::storage::Storage;
use catalog::{Exposure, ToolDef, DEFINITIONS};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// File snapshots older than this many days are pruned; the newest version of
/// each path is always kept regardless of age.
pub const VERSION_RETENTION_DAYS: i64 = 5;

pub fn operation_hash(tool: &str, workspace: &Path, arguments: &str) -> String {
    let args: Value = serde_json::from_str(arguments).unwrap_or_else(|_| json!({}));
    let canonical = serde_json::to_string(&args).unwrap_or_else(|_| arguments.to_string());
    crate::storage::sha256_hex(
        format!("v1\u{1F}{}\u{1F}{}\u{1F}{}", tool, workspace.display(), canonical).as_bytes(),
    )
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ToolResult {
    pub output: String,
    pub is_error: bool,
}

impl ToolResult {
    pub fn ok(output: impl Into<String>) -> Self { Self { output: output.into(), is_error: false } }
    pub fn err(output: impl Into<String>) -> Self { Self { output: output.into(), is_error: true } }
}

pub type AskPending = Arc<tokio::sync::Mutex<HashMap<String, tokio::sync::oneshot::Sender<Value>>>>;

/// Bridge from the `ask` tool to the chat window. `None` emitter means a
/// non-interactive run (scheduler/tests): the tool fails instead of hanging.
#[derive(Clone)]
pub struct AskBridge {
    pub pending: AskPending,
    pub emit: Option<Arc<dyn Fn(Value) + Send + Sync>>,
}

impl AskBridge {
    pub fn new(
        pending: AskPending,
        emit: Option<Arc<dyn Fn(Value) + Send + Sync>>,
    ) -> Self {
        Self { pending, emit }
    }
}

static EXTRA_DEFINITIONS: &[ToolDef] = &[
    ToolDef {
        name: "ask",
        exposure: Exposure::Core,
        description: "Ask the user a structured question with selectable options; pauses the turn until answered. Put the recommended option first and mark it recommended.",
        parameters_json: r###"{"type":"object","properties":{"question":{"type":"string","description":"Question to show the user"},"header":{"type":"string","description":"Short form title"},"options":{"type":"array","items":{"type":"object","properties":{"label":{"type":"string"},"description":{"type":"string"},"recommended":{"type":"boolean"}},"required":["label"]}},"multiple":{"type":"boolean","description":"Allow selecting several options"},"allow_custom":{"type":"boolean","description":"Allow a free-text answer in addition to options"}},"required":["question"]}"###,
        concurrency_safe: false,
    },
    ToolDef {
        name: "learn",
        exposure: Exposure::Normal,
        description: "Store one durable reusable lesson in memory and optionally create or update a learned skill playbook.",
        parameters_json: r###"{"type":"object","properties":{"memory":{"type":"string","description":"Self-contained lesson: what, when and why"},"context":{"type":"string","description":"Where the lesson came from (optional)"},"skill":{"type":"object","properties":{"action":{"type":"string","enum":["create","update"]},"name":{"type":"string"},"description":{"type":"string"},"body":{"type":"string"}},"required":["action","name","description","body"]}},"required":["memory"]}"###,
        concurrency_safe: false,
    },
];

pub(crate) fn extra_definitions() -> &'static [ToolDef] {
    EXTRA_DEFINITIONS
}

fn all_definitions() -> impl Iterator<Item = &'static ToolDef> {
    DEFINITIONS.iter().chain(EXTRA_DEFINITIONS.iter())
}

fn augment_schema(mut schema: ToolSchema, name: &str) -> ToolSchema {
    match name {
        "fs_read" => {
            schema.description.push_str(
                " Первая строка [path#TAG] — якорь содержимого для edit_file. Селектор в path: :50-100, :5-16,40-80, :N (с N до конца), :A+C, :-N (хвост), :raw, :summary; большие файлы без селектора возвращают структурное саммари с диапазонами для перечитывания.",
            );
        }
        "edit_file" => {
            schema.description.push_str(
                " Если передан expected_hash (TAG из [path#TAG] или хеш из ответа fs_read/edit_file), устаревший файл отклоняется без записи. old_text/pattern без совпадений — ошибка, файл не меняется.",
            );
            if let Some(properties) = schema
                .parameters
                .get_mut("properties")
                .and_then(Value::as_object_mut)
            {
                properties.insert(
                    "expected_hash".into(),
                    json!({
                        "type": "string",
                        "description": "Optional content anchor from fs_read [path#TAG]; rejects the edit if the file changed"
                    }),
                );
            }
        }
        "todowrite" => {
            schema.description.push_str(
                " op=\"append\" дописывает items в конец, op=\"view\" только показывает план, op=\"drop\" помечает шаги выполненными как cancelled.",
            );
            if let Some(properties) = schema
                .parameters
                .get_mut("properties")
                .and_then(Value::as_object_mut)
            {
                properties.insert(
                    "op".into(),
                    json!({
                        "type": "string",
                        "enum": ["view", "append", "drop"],
                        "description": "Optional operation: append pending items, drop/abandon items, or view the plan"
                    }),
                );
            }
        }
        "skill_read" | "skill_list" => {
            schema.description.push_str(
                " Also finds project skills under .agents/skills and .claude/skills of the active workspace.",
            );
        }
        _ => {}
    }
    schema
}

pub struct ToolRegistry {
    pub workspace: PathBuf,
    pub data_dir: PathBuf,
    pub loaded_deferred: HashSet<String>,
    pub embedder: Option<Box<dyn Embedder>>,
    pub browser: portable::BrowserState,
    pub processes: HashMap<String, std::process::Child>,
    pub todo_carried_over: bool,
    pub ask: Option<AskBridge>,
    /// Tools hidden from this run (for example, interactive/non-isolated tools
    /// in one-shot subagent tasks).
    pub disabled_tools: HashSet<String>,
}

impl ToolRegistry {
    pub fn new(workspace: PathBuf, data_dir: PathBuf) -> Self {
        Self {
            workspace,
            data_dir,
            loaded_deferred: HashSet::new(),
            embedder: Some(crate::embeddings::default_embedder()),
            browser: portable::BrowserState::default(),
            processes: HashMap::new(),
            todo_carried_over: false,
            ask: None,
            disabled_tools: HashSet::new(),
        }
    }

    /// Copies an existing file into `<data_dir>/versions` and records the restore
    /// point. A missing file needs no snapshot. Any failure is an error: the caller
    /// must cancel the mutation instead of changing the file without a restore point.
    fn snapshot_file(&self, storage: &Storage, path: &Path) -> Result<Option<FileVersion>, String> {
        if !path.exists() {
            return Ok(None);
        }
        let dir = self.data_dir.join("versions");
        let path_str = path.to_string_lossy().into_owned();
        let failed = |detail: String| {
            format!("Версия для восстановления не сохранена, изменение отменено: {detail}")
        };
        let bytes = std::fs::read(path).map_err(|error| failed(error.to_string()))?;
        let hash = crate::storage::sha256_hex(&bytes);
        // Same content as the last snapshot of this path: reuse it instead of
        // creating a duplicate row/copy.
        if let Some(mut latest) = storage
            .list_file_versions(&path_str)
            .map_err(|error| failed(error.to_string()))?
            .into_iter()
            .next()
        {
            let existing_path = resolve_version_file(Some(&dir), &path_str, &latest);
            let exists = existing_path.as_ref().map(|path| path.is_file()).unwrap_or(false);
            let existing_hash = latest.content_hash.clone().or_else(|| {
                existing_path
                    .as_ref()
                    .filter(|path| path.is_file())
                    .and_then(|path| std::fs::read(path).ok())
                    .map(|bytes| crate::storage::sha256_hex(&bytes))
            });
            if exists && existing_hash.as_deref() == Some(hash.as_str()) {
                if latest.content_hash.is_none()
                    && let Err(error) = storage.conn.execute(
                        "UPDATE file_versions SET content_hash = ?1 WHERE id = ?2",
                        rusqlite::params![hash, latest.id],
                    )
                {
                    eprintln!("file_versions: не удалось обновить хеш #{}: {error}", latest.id);
                } else {
                    latest.content_hash = Some(hash);
                }
                let _ = storage.prune_file_versions_for_path(
                    &path_str,
                    Some(&dir),
                    VERSION_RETENTION_DAYS,
                );
                return Ok(Some(latest));
            }
        }
        std::fs::create_dir_all(&dir).map_err(|error| failed(error.to_string()))?;
        let created = crate::storage::now_iso8601();
        storage
            .conn
            .execute(
                "INSERT INTO file_versions (path, stored_at, created_at, content_hash)
                 VALUES (?1, '', ?2, ?3)",
                rusqlite::params![path_str, created, hash],
            )
            .map_err(|error| failed(error.to_string()))?;
        let id = storage.conn.last_insert_rowid();
        let snapshot = dir.join(format!(
            "{}.v{}",
            crate::storage::sha256_hex(path_str.as_bytes()),
            id
        ));
        let snapshot_str = snapshot.to_string_lossy().into_owned();
        if let Err(error) = std::fs::write(&snapshot, &bytes) {
            let _ = storage.conn.execute("DELETE FROM file_versions WHERE id = ?1", [id]);
            let _ = std::fs::remove_file(&snapshot);
            return Err(failed(error.to_string()));
        }
        if let Err(error) = storage.conn.execute(
            "UPDATE file_versions SET stored_at = ?1 WHERE id = ?2",
            rusqlite::params![snapshot_str, id],
        ) {
            let _ = storage.conn.execute("DELETE FROM file_versions WHERE id = ?1", [id]);
            let _ = std::fs::remove_file(&snapshot);
            return Err(failed(error.to_string()));
        }
        let version = FileVersion {
            id,
            path: path_str.clone(),
            stored_at: snapshot_str,
            created_at: created,
            content_hash: Some(hash),
        };
        if let Err(error) =
            storage.prune_file_versions_for_path(&path_str, Some(&dir), VERSION_RETENTION_DAYS)
        {
            eprintln!("file_versions prune после снапшота: {error}");
        }
        Ok(Some(version))
    }

    pub fn definitions() -> &'static [catalog::ToolDef] { DEFINITIONS }

    pub fn find(name: &str) -> Option<&'static catalog::ToolDef> {
        all_definitions().find(|definition| definition.name == name)
    }

    pub fn exposure_counts() -> (usize, usize, usize) {
        let mut core = 0; let mut normal = 0; let mut deferred = 0;
        for definition in all_definitions() {
            match definition.exposure {
                Exposure::Core => core += 1,
                Exposure::Normal => normal += 1,
                Exposure::Deferred => deferred += 1,
            }
        }
        (core, normal, deferred)
    }

    fn schema_from_definition(definition: &ToolDef) -> ToolSchema {
        augment_schema(
            ToolSchema {
                name: definition.name.into(),
                description: definition.description.into(),
                parameters: serde_json::from_str(definition.parameters_json)
                    .unwrap_or_else(|_| json!({"type":"object","properties":{}})),
            },
            definition.name,
        )
    }

    pub fn schemas(&self) -> Vec<ToolSchema> {
        all_definitions()
            .filter(|d| d.exposure != Exposure::Deferred || self.loaded_deferred.contains(d.name))
            .filter(|d| !self.disabled_tools.contains(d.name))
            .map(Self::schema_from_definition)
            .collect()
    }

    pub fn all_schemas() -> Vec<ToolSchema> {
        all_definitions().map(Self::schema_from_definition).collect()
    }

    fn path(&self, args: &Value, key: &str) -> PathBuf {
        let raw = args.get(key).and_then(Value::as_str).unwrap_or(".");
        let path = Path::new(raw);
        if path.is_absolute() { path.to_path_buf() } else { self.workspace.join(path) }
    }

    pub async fn execute(&mut self, storage: &mut Storage, call: &ToolCall) -> ToolResult {
        let args: Value = serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
        if Self::find(&call.name).is_none() && !call.name.starts_with("mcp__") {
            return ToolResult::err(format!("неизвестный инструмент: {}", call.name));
        }
        if self.disabled_tools.contains(&call.name) {
            return ToolResult::err(format!(
                "инструмент {} недоступен в фоновой задаче субагента",
                call.name
            ));
        }
        let started_at = crate::storage::now_iso8601();
        let started = Instant::now();
        let workspace = self.workspace.to_string_lossy().into_owned();
        let args_hash = operation_hash(&call.name, &self.workspace, &call.arguments);
        if let Ok(Some(active)) = storage.find_active_operation(&call.name, &args_hash) {
            let message = if active.state == "unknown" {
                format!(
                    "Эта операция ({}) уже отправлялась и осталась без ответа (operation #{}, outcome: unknown). Повтор запрещён, пока исход не проверен.",
                    call.name, active.id
                )
            } else {
                format!(
                    "Операция {} #{} ещё выполняется ({}). Дождись результата или проверь состояние, а не запускай копию.",
                    call.name, active.id, active.state
                )
            };
            let mut action = NewAction::tool("tauri", "", &call.name);
            action.args_summary = audit::summary(&call.name, &call.arguments);
            action.outcome = "failed".into();
            action.error = Some(audit::scrub(&message, Some(&call.name), 500));
            let _ = storage.record_action(action);
            audit::log_latency(&self.data_dir, &format!("tool={} outcome=refused reason=duplicate", call.name));
            return ToolResult::err(message);
        }
        let mut operation_id: Option<i64> = None;
        match storage.claim_operation(
            &call.name,
            &args_hash,
            &crate::storage::repo::uuid_like(),
            Some(&workspace),
            args.get("path").or_else(|| args.get("url")).and_then(Value::as_str),
        ) {
            Ok(operation) => operation_id = Some(operation.id),
            Err(error) => audit::log_latency(
                &self.data_dir,
                &format!("journal_failed stage=claim tool={} err={error}", call.name),
            ),
        }
        let result = if call.name == "macro" {
            match self.macro_tool(storage, &args).await {
                Ok(output) => ToolResult::ok(output),
                Err(error) => ToolResult::err(error),
            }
        } else {
            match self.dispatch(storage, &call.name, &args).await {
                Ok(output) => ToolResult::ok(output),
                Err(error) => ToolResult::err(error),
            }
        };
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let secret_tool = call.name.starts_with("secret_");
        let journal_result = if secret_tool {
            "<redacted>".to_string()
        } else {
            audit::scrub(&result.output, Some(&call.name), 450)
        };
        if let Some(id) = operation_id {
            let (state, outcome) = if result.is_error { ("failed", "failed") } else { ("succeeded", "done") };
            let note = Some(format!("duration_ms={elapsed_ms}; {journal_result}"));
            if let Err(error) = storage.finish_operation(id, state, outcome, note.as_deref()) {
                audit::log_latency(
                    &self.data_dir,
                    &format!("journal_failed stage=finish op={id} tool={} err={error}", call.name),
                );
            }
        }
        let args_summary = audit::summary(&call.name, &call.arguments);
        let mut action = NewAction::tool("tauri", "", &call.name);
        action.args_summary = args_summary.clone();
        action.outcome = if result.is_error { "failed" } else { "done" }.into();
        action.error = if result.is_error { Some(journal_result.clone()) } else { None };
        if let Err(error) = storage.record_action(action) {
            audit::log_latency(
                &self.data_dir,
                &format!("journal_failed stage=action tool={} err={error}", call.name),
            );
        }
        audit::log_latency(
            &self.data_dir,
            &format!(
                "tool={} start={} end={} duration_ms={} outcome={}",
                call.name,
                started_at,
                crate::storage::now_iso8601(),
                elapsed_ms,
                if result.is_error { "error" } else { "ok" }
            ),
        );
        if ["ui", "mouse", "keyboard", "clipboard"].contains(&call.name.as_str()) {
            audit::log_ui_action(
                &self.data_dir,
                &call.name,
                &call.arguments,
                result.is_error,
                &result.output,
            );
        }
        result
    }

    async fn macro_tool(&mut self, storage: &mut Storage, args: &Value) -> Result<String, String> {
        let script = args.get("script").and_then(Value::as_str).unwrap_or("");
        if script.trim().is_empty() {
            return Err(macro_lang::MACRO_HELP.to_string());
        }
        let steps = macro_lang::parse_script(script).map_err(|error| {
            format!(
                "Строка {} не разобрана: «{}». {}",
                error.line, error.text, macro_lang::MACRO_HELP
            )
        })?;
        if steps.is_empty() {
            return Err(macro_lang::MACRO_HELP.to_string());
        }
        if steps.len() > macro_lang::MACRO_STEP_LIMIT {
            return Err(format!(
                "В скрипте {} шагов, максимум {}. Длинную последовательность раздели на несколько вызовов.",
                steps.len(),
                macro_lang::MACRO_STEP_LIMIT
            ));
        }
        let total = steps.len();
        let mut outputs = Vec::with_capacity(total);
        let mut executed = 0usize;
        let mut failed_tool: Option<String> = None;
        for step in &steps {
            if step.call.name == "__wait" {
                let wait_args: Value = serde_json::from_str(&step.call.arguments).unwrap_or_else(|_| json!({}));
                let seconds = wait_args.get("seconds").and_then(Value::as_f64).unwrap_or(0.0).max(0.0);
                tokio::time::sleep(Duration::from_secs_f64(seconds)).await;
                executed += 1;
                outputs.push(format!("wait {seconds}"));
                continue;
            }
            let result = if let Some(reason) = crate::safety::irreversible_refusal(&step.call.name, &step.call.arguments) {
                ToolResult::err(format!("ОТКАЗ: {reason}"))
            } else {
                Box::pin(self.execute(storage, &step.call)).await
            };
            outputs.push(result.output.clone());
            executed += 1;
            if result.is_error {
                failed_tool = Some(step.call.name.clone());
                break;
            }
        }
        let mut head = format!("Выполнено {executed} из {total}.");
        if let Some(tool) = &failed_tool {
            head.push_str(&format!(" Остановился на шаге {executed} ({tool})."));
        }
        let numbered: Vec<String> = outputs
            .iter()
            .enumerate()
            .map(|(index, output)| format!("{}. {output}", index + 1))
            .collect();
        let body = macro_lang::bounded_macro_output(&numbered);
        let text = if body.is_empty() { head } else { format!("{head}\n{body}") };
        if failed_tool.is_some() { Err(text) } else { Ok(text) }
    }

    async fn dispatch(&mut self, storage: &mut Storage, name: &str, args: &Value) -> Result<String, String> {
        let action = args.get("action").and_then(Value::as_str).unwrap_or("");
        match name {
            "tool_load" => {
                let names: Vec<String> = args.get("names").and_then(Value::as_array)
                    .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
                    .unwrap_or_default();
                if names.is_empty() { return Err("names обязателен".into()); }
                let mut loaded = Vec::new();
                let mut unknown = Vec::new();
                for item in names {
                    if Self::find(&item).is_some() { self.loaded_deferred.insert(item.clone()); loaded.push(item); }
                    else { unknown.push(item); }
                }
                let mut out = format!("Загружены схемы: {}", loaded.join(", "));
                if !unknown.is_empty() { out.push_str(&format!("\nНеизвестные: {}", unknown.join(", "))); }
                Ok(out)
            }
            "fs_list" => {
                let path = self.path(args, "path");
                let mut entries = Vec::new();
                for entry in std::fs::read_dir(&path).map_err(|e| e.to_string())? {
                    let entry = entry.map_err(|e| e.to_string())?;
                    let meta = entry.metadata().map_err(|e| e.to_string())?;
                    entries.push(format!("{}{} · {} б", entry.file_name().to_string_lossy(), if meta.is_dir() { "/" } else { "" }, meta.len()));
                }
                entries.sort();
                Ok(entries.join("\n"))
            }
            "fs_read" => {
                let raw_path = args.get("path").and_then(Value::as_str).unwrap_or(".");
                let (path, display_path, selector) = parse_fs_selector(raw_path, &self.workspace);
                let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                let text = String::from_utf8(bytes.clone())
                    .map_err(|_| format!("файл не является UTF-8 текстом: {}", path.display()))?;
                let tag = anchor_tag(&bytes);
                let lines: Vec<&str> = text.lines().collect();
                let total = lines.len();
                if let Some(selector) = selector {
                    if selector.summary {
                        if let Some(summary) = structural_summary(&display_path, &lines, &tag) {
                            return Ok(summary);
                        }
                        return Ok(format!(
                            "[{display_path}#{tag}]\nСтруктурных объявлений не найдено; всего {total} строк. Читай диапазоном {display_path}:1-{limit}.",
                            limit = total.clamp(1, 200)
                        ));
                    }
                    if selector.ranges.is_empty() {
                        if selector.raw {
                            return Ok(text);
                        }
                        let intervals = if total == 0 { Vec::new() } else { vec![(1usize, total.min(SELECTOR_TOTAL_LIMIT))] };
                        let mut out = vec![format!("[{display_path}#{tag}]")];
                        out.push(format_selected_lines(&lines, &intervals, false));
                        if total > SELECTOR_TOTAL_LIMIT {
                            out.push(format!("[обрезано: показано {SELECTOR_TOTAL_LIMIT} из {total} строк]"));
                        }
                        return Ok(out.join("\n").trim_end().to_string());
                    }
                    let (intervals, truncated) = resolve_selector_ranges(total, &selector);
                    if intervals.is_empty() {
                        return Ok(format!(
                            "[{display_path}#{tag}]\nДиапазон за пределами файла (строк: {total})."
                        ));
                    }
                    let body = format_selected_lines(&lines, &intervals, selector.raw);
                    let mut out = if selector.raw {
                        body
                    } else {
                        format!("[{display_path}#{tag}]\n{body}")
                    };
                    if truncated {
                        out.push_str("\n[обрезано: показана часть диапазона; читай продолжение следующим диапазоном]");
                    }
                    return Ok(out);
                }
                let offset_arg = args.get("offset").and_then(Value::as_i64);
                let limit_arg = args.get("limit").and_then(Value::as_u64);
                if offset_arg.is_none() && limit_arg.is_none() && total >= 300
                    && let Some(summary) = structural_summary(&display_path, &lines, &tag)
                {
                    return Ok(summary);
                }
                let offset = offset_arg.unwrap_or(1);
                let limit = limit_arg.unwrap_or(200).min(20_000) as usize;
                let (start, end) = if offset < 0 {
                    let tail = (-offset) as usize;
                    (total.saturating_sub(tail), total)
                } else {
                    let start = (offset.max(1) as usize).saturating_sub(1);
                    (start, (start + limit).min(total))
                };
                let mut out = vec![format!("[{display_path}#{tag}]")];
                if start < end {
                    for (index, line) in lines[start..end].iter().enumerate() {
                        out.push(format!("{:>4}: {}", start + index + 1, line));
                    }
                }
                if end < total {
                    out.push(format!("[обрезано: показано {end} из {total}, продолжение offset={}]", end + 1));
                }
                Ok(out.join("\n"))
            }
            "fs_write" => {
                let path = self.path(args, "path");
                let content = args.get("content").and_then(Value::as_str).unwrap_or("");
                if crate::safety::TruncationGuard::is_placeholder(content) {
                    return Err(crate::safety::TruncationGuard::warning(content));
                }
                if let Some(expected) = args.get("expected_hash").and_then(Value::as_str)
                    && path.exists()
                {
                    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                    let actual = anchor_tag(&bytes);
                    if normalize_expected_hash(expected) != actual {
                        return Err(format!(
                            "Файл изменился: ожидался якорь #{}, сейчас #{actual}. Перечитай fs_read и повтори.",
                            normalize_expected_hash(expected)
                        ));
                    }
                }
                self.snapshot_file(storage, &path)?;
                if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
                std::fs::write(&path, content).map_err(|e| e.to_string())?;
                let tag = anchor_tag(content.as_bytes());
                Ok(format!("записано: {} ({} символов; якорь #{tag})", path.display(), content.chars().count()))
            }
            "edit_file" => {
                let path = self.path(args, "path");
                let original_bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                let text = String::from_utf8(original_bytes.clone())
                    .map_err(|_| format!("файл не является UTF-8 текстом: {}", path.display()))?;
                if let Some(expected) = args.get("expected_hash").and_then(Value::as_str).filter(|value| !value.trim().is_empty()) {
                    let actual = anchor_tag(&original_bytes);
                    if normalize_expected_hash(expected) != actual {
                        return Err(format!(
                            "Файл изменился: ожидался якорь #{}, сейчас #{actual}. Правка отменена; перечитай fs_read и повтори.",
                            normalize_expected_hash(expected)
                        ));
                    }
                }
                let new_text = args.get("new_text").and_then(Value::as_str).unwrap_or("");
                let replace_all = args.get("replace_all").and_then(Value::as_bool).unwrap_or(false);
                let mut note = String::new();
                let updated = if let Some(old) = args.get("old_text").and_then(Value::as_str) {
                    if old.is_empty() { return Err("old_text пуст".into()); }
                    let matches = text.matches(old).count();
                    if matches == 0 {
                        return Err("old_text не найден в файле; файл не изменён. Перечитай fs_read и уточни цитату.".into());
                    }
                    if replace_all {
                        text.replace(old, new_text)
                    } else {
                        if matches > 1 {
                            note = format!(" (найдено совпадений: {matches}; заменено первое — для всех replace_all=true)");
                        }
                        text.replacen(old, new_text, 1)
                    }
                } else if let Some(pattern) = args.get("pattern").and_then(Value::as_str) {
                    let regex = Regex::new(pattern).map_err(|e| e.to_string())?;
                    let matches = regex.find_iter(&text).count();
                    if matches == 0 {
                        return Err("pattern не найден в файле; файл не изменён.".into());
                    }
                    if replace_all {
                        regex.replace_all(&text, new_text).to_string()
                    } else {
                        if matches > 1 {
                            note = format!(" (найдено совпадений: {matches}; заменено первое — для всех replace_all=true)");
                        }
                        regex.replace(&text, new_text).to_string()
                    }
                } else {
                    let start = args.get("start").and_then(Value::as_i64).ok_or("нужен old_text, pattern или start")? as usize;
                    let end = args.get("end").and_then(Value::as_i64).unwrap_or(start as i64) as usize;
                    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
                    if start == 0 || start > lines.len() || end < start { return Err("некорректный диапазон строк".into()); }
                    lines.splice(start - 1..end.min(lines.len()), new_text.split('\n').map(str::to_string));
                    lines.join("\n")
                };
                if updated == text {
                    return Err("Правка ничего не меняет; файл не изменён.".into());
                }
                self.snapshot_file(storage, &path)?;
                std::fs::write(&path, &updated).map_err(|e| e.to_string())?;
                let tag = anchor_tag(updated.as_bytes());
                Ok(format!(
                    "изменено: {} ({} → {} символов; якорь #{tag}){note}",
                    path.display(),
                    text.chars().count(),
                    updated.chars().count()
                ))
            }
            "apply_patch" => {
                let path = self.path(args, "path");
                let patch = if let Some(text) = args.get("patch").and_then(Value::as_str) { text.to_string() }
                    else if let Some(file) = args.get("patch_file").and_then(Value::as_str) {
                        std::fs::read_to_string(file).map_err(|e| e.to_string())?
                    } else { return Err("patch или patch_file обязателен".into()); };
                let before = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                let after = portable::apply_unified_patch(&before, &patch)?;
                self.snapshot_file(storage, &path)?;
                std::fs::write(&path, &after).map_err(|e| e.to_string())?;
                Ok(format!("патч применён: {} ({} → {} символов)", path.display(), before.chars().count(), after.chars().count()))
            }
            "read_many" => {
                let paths = args.get("paths").and_then(Value::as_array).ok_or("paths обязателен")?;
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(1000).min(10_000) as usize;
                let mut out = Vec::new();
                for value in paths.iter().take(200) {
                    let Some(raw) = value.as_str() else { continue };
                    let path = if Path::new(raw).is_absolute() { PathBuf::from(raw) } else { self.workspace.join(raw) };
                    match std::fs::read_to_string(&path) {
                        Ok(text) => {
                            let lines: Vec<&str> = text.lines().take(limit).collect();
                            out.push(format!("=== {} ===\n{}", path.display(), lines.join("\n")));
                        }
                        Err(error) => out.push(format!("=== {} ===\nОШИБКА: {error}", path.display())),
                    }
                }
                Ok(out.join("\n\n"))
            }
            "fs_copy" => {
                let from = self.path(args, "from"); let to = self.path(args, "to");
                if to.exists() && args.get("overwrite").and_then(Value::as_bool) != Some(true) {
                    return Err("цель существует; overwrite: true чтобы перезаписать".into());
                }
                if to.exists() && to.is_file() {
                    self.snapshot_file(storage, &to)?;
                }
                if from.is_dir() { copy_dir(&from, &to).map_err(|e| e.to_string())?; }
                else { std::fs::copy(&from, &to).map_err(|e| e.to_string())?; }
                Ok(format!("скопировано: {} → {}", from.display(), to.display()))
            }
            "fs_move" => {
                let from = self.path(args, "from"); let to = self.path(args, "to");
                if to.exists() && args.get("overwrite").and_then(Value::as_bool) != Some(true) {
                    return Err("цель существует; overwrite: true чтобы перезаписать".into());
                }
                if to.exists() && to.is_file() {
                    self.snapshot_file(storage, &to)?;
                }
                std::fs::rename(&from, &to).or_else(|_| { std::fs::copy(&from, &to)?; std::fs::remove_file(&from) }).map_err(|e| e.to_string())?;
                Ok(format!("перемещено: {} → {}", from.display(), to.display()))
            }
            "fs_mkdir" => {
                let path = self.path(args, "path");
                std::fs::create_dir_all(&path).map_err(|e| e.to_string())?;
                Ok(format!("создано: {}", path.display()))
            }
            "fs_grep" => {
                let root = self.path(args, "path");
                fs_grep(&self.workspace, &root, args).await
            }
            "fs_glob" => {
                let pattern = args.get("pattern").and_then(Value::as_str).ok_or("pattern обязателен")?;
                let glob = glob_to_regex(pattern);
                let root = self.path(args, "path");
                let out: Vec<String> = collect_files(&root, 20_000).into_iter()
                    .filter_map(|file| {
                        let rel = file.strip_prefix(&root).ok()?.to_string_lossy().replace('\\', "/");
                        glob.is_match(&rel).then(|| file.display().to_string())
                    }).collect();
                Ok(out.join("\n"))
            }
            "fs_tree" => {
                let root = self.path(args, "path");
                let depth = args.get("depth").and_then(Value::as_u64).unwrap_or(4).min(8) as usize;
                let mut out = Vec::new();
                tree(&root, "", depth, &mut out);
                Ok(out.join("\n"))
            }
            "project_overview" => {
                let root = self.path(args, "path");
                Ok(project_overview(&root))
            }
            "search_code" => {
                let query = args.get("query").and_then(Value::as_str).ok_or("query обязателен")?;
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(8) as usize;
                workspace_index::search_code(storage, self.embedder.as_deref(), &self.workspace, query, limit)
            }
            "index_workspace" => {
                let root = self.path(args, "path");
                workspace_index::index_workspace(storage, self.embedder.as_deref(), &root)
            }
            "bash" => {
                let command = args.get("command").and_then(Value::as_str).ok_or("command обязателен")?;
                let cwd = args.get("cwd").and_then(Value::as_str).map(PathBuf::from).unwrap_or_else(|| self.workspace.clone());
                let timeout_ms = args.get("timeout_ms").and_then(Value::as_u64).unwrap_or(600_000).min(600_000);
                let cap = if args.get("max_output").and_then(Value::as_bool) == Some(true) { 200_000 } else { 20_000 };
                let child = shell_command(command).kill_on_drop(true).current_dir(&cwd)
                    .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).output();
                let output = tokio::time::timeout(Duration::from_millis(timeout_ms), child).await
                    .map_err(|_| format!("команда превысила таймаут {timeout_ms} мс"))?.map_err(|e| e.to_string())?;
                let mut text = String::from_utf8_lossy(&output.stdout).to_string();
                let err = String::from_utf8_lossy(&output.stderr);
                if !err.is_empty() { text.push_str(&err); }
                if text.chars().count() > cap {
                    let omitted = text.chars().count() - cap;
                    text = text.chars().take(cap).collect::<String>() + &format!("\n[обрезано: ещё {omitted} символов; max_output: true поднимает лимит]");
                }
                Ok(if output.status.success() { text } else { format!("{}\n[exit {}]", text, output.status.code().unwrap_or(-1)) })
            }
            "git" | "git_status" | "git_diff" | "git_log" | "git_commit" | "git_stash" => self.git(storage, name, action, args).await,
            "todowrite" => {
                let (reply, carried) =
                    crate::todos::tool_todowrite(storage, args, self.todo_carried_over)?;
                self.todo_carried_over = carried;
                Ok(reply)
            }
            "todo_read" => crate::todos::tool_todo_read(storage, self.todo_carried_over),
            "memory_add" => {
                let text = args.get("text").and_then(Value::as_str).ok_or("text обязателен")?;
                let supersedes: Option<Vec<i64>> = match args.get("supersedes_id") {
                    None | Some(Value::Null) => None,
                    Some(Value::Number(number)) => {
                        let id = number.as_i64().filter(|id| *id > 0)
                            .ok_or("supersedes_id: ожидается положительный целый id или массив id.")?;
                        Some(vec![id])
                    }
                    Some(Value::String(raw)) => {
                        let id = raw.trim().trim_start_matches('#').parse::<i64>().ok().filter(|id| *id > 0)
                            .ok_or("supersedes_id: ожидается положительный целый id или массив id.")?;
                        Some(vec![id])
                    }
                    Some(Value::Array(items)) => {
                        let mut ids = Vec::with_capacity(items.len());
                        for item in items {
                            let id = item.as_i64().filter(|id| *id > 0)
                                .ok_or("supersedes_id: ожидается список целых положительных id.")?;
                            ids.push(id);
                        }
                        ids.sort_unstable();
                        ids.dedup();
                        if ids.len() < 2 {
                            return Err("supersedes_id: для слияния нужны минимум два разных id.".into());
                        }
                        Some(ids)
                    }
                    Some(_) => return Err("supersedes_id: ожидается положительный целый id или массив id.".into()),
                };
                let mut input = MemoryInput::new(text);
                if let Some(kind) = args.get("kind").and_then(Value::as_str) { input.kind = kind.into(); }
                if let Some(area) = args.get("area").and_then(Value::as_str) { input.area = area.into(); }
                if let Some(quote) = args.get("quote").and_then(Value::as_str) { input.quote = Some(quote.into()); }
                input.pinned = args.get("pinned").and_then(Value::as_bool).unwrap_or(false);
                input.importance = if args.get("critical").and_then(Value::as_bool) == Some(true) { 2 } else { 1 };
                input.local_only = args.get("local_only").and_then(Value::as_bool).unwrap_or(false);
                input.source = Some("chat".into());
                let (record, archived_ids) = match supersedes {
                    None => (storage.add_memory(input).map_err(|e| e.to_string())?, Vec::new()),
                    Some(ids) if ids.len() == 1 => {
                        let old_id = ids[0];
                        let record = storage.supersede_memory(old_id, input).map_err(|e| e.to_string())?;
                        (record, vec![old_id])
                    }
                    Some(ids) => {
                        storage.merge_memory_sources(&ids, input).map_err(|e| e.to_string())?
                    }
                };
                if let Some(embedder) = self.embedder.as_deref() {
                    let _ = EmbeddingsService::index_memory(storage, embedder, record.id, &record.content);
                }
                if archived_ids.is_empty() {
                    Ok(format!("память #{} сохранена: {}", record.id, record.content))
                } else {
                    let archived = archived_ids.iter().map(|id| format!("#{id}")).collect::<Vec<_>>().join(", ");
                    Ok(format!("память #{} сохранена: {}; архивировано: {archived}", record.id, record.content))
                }
            }
            "memory_search" => {
                let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(10) as usize;
                let filter = SearchFilter {
                    scope: args.get("scope").and_then(Value::as_str).map(str::to_string),
                    project: args.get("project").and_then(Value::as_str).map(str::to_string),
                    include_history: args.get("history").and_then(Value::as_bool).unwrap_or(false),
                    source: args.get("source").and_then(Value::as_str).map(str::to_string),
                };
                let hits = if query.trim().is_empty() {
                    storage.list_memories(filter.include_history).map_err(|e| e.to_string())?.into_iter()
                        .take(limit).map(|item| format!("#{} [{}] {}{}", item.id, item.area, if item.pinned { "📌 " } else { "" }, item.content)).collect::<Vec<_>>()
                } else {
                    MemoryService::search_hybrid(storage, self.embedder.as_deref(), query, limit, &filter).map_err(|e| e.to_string())?.hits
                        .into_iter().map(|hit| format!("#{} [{}] ({:.3}) {}", hit.item.id, hit.item.area, hit.score, hit.item.content)).collect()
                };
                MemoryService::touch(storage, &hits.iter().filter_map(|line| line.strip_prefix('#')?.split_whitespace().next()?.parse().ok()).collect::<Vec<i64>>()).ok();
                if hits.is_empty() { Ok("ничего не найдено".into()) } else { Ok(hits.join("\n")) }
            }
            "memory_list" => {
                let include = args.get("history").and_then(Value::as_bool).unwrap_or(false);
                let items = storage.list_memories(include).map_err(|e| e.to_string())?;
                Ok(items.into_iter().map(|item| format!("#{} [{}] {}{}", item.id, item.area, if item.pinned { "📌 " } else { "" }, item.content)).collect::<Vec<_>>().join("\n"))
            }
            "memory_forget" => {
                let raw_query = match args.get("query") {
                    Some(Value::String(text)) => text.trim().to_string(),
                    Some(Value::Number(number)) => number.to_string(),
                    _ => String::new(),
                };
                let numeric_id = args.get("id").and_then(Value::as_i64).or_else(|| {
                    let text = raw_query.trim().trim_start_matches('#');
                    text.parse::<i64>().ok().filter(|id| *id > 0)
                });
                let mode = args.get("mode").and_then(Value::as_str).unwrap_or("forget").to_lowercase();
                if mode != "forget" && mode != "avoid" {
                    return Err("mode: forget | avoid".into());
                }
                let preview = args.get("preview").and_then(Value::as_bool)
                    .or_else(|| args.get("dry_run").and_then(Value::as_bool))
                    .unwrap_or(false);
                let include_history = args.get("history").and_then(Value::as_bool).unwrap_or(false);
                let scope = args.get("scope").and_then(Value::as_str).unwrap_or("current").to_lowercase();
                let project = args.get("project").and_then(Value::as_str);
                let mut targets: Vec<crate::storage::repo::MemoryRecord> = Vec::new();
                if let Some(id) = numeric_id {
                    if let Some(item) = storage.get_memory(id).map_err(|e| e.to_string())? {
                        targets.push(item);
                    }
                } else if raw_query.is_empty() {
                    return Err("query обязателен: id или текст".into());
                } else {
                    let regex = Regex::new(&format!("(?i){}", regex::escape(&raw_query))).map_err(|e| e.to_string())?;
                    for item in storage.list_memories(include_history).map_err(|e| e.to_string())? {
                        if scope == "user" && item.scope != "user" { continue; }
                        if scope == "project" && (
                            item.scope != "project"
                            || project.is_some_and(|root| item.workspace_root.as_deref() != Some(root))
                        ) { continue; }
                        if regex.is_match(&item.content) { targets.push(item); }
                    }
                }
                if targets.is_empty() { return Ok("не нашёл записей для удаления".into()); }
                let ids: Vec<i64> = targets.iter().map(|item| item.id).collect();
                let listing = targets.iter()
                    .map(|item| format!("#{} [{}] {}", item.id, item.area, item.content))
                    .collect::<Vec<_>>().join("\n");
                if preview {
                    let action = if mode == "avoid" { "скрыть (avoid)" } else { "удалить (forget)" };
                    return Ok(format!(
                        "Предпросмотр: {action}. Будут затронуты:\n{listing}\nНичего не изменено."
                    ));
                }
                if mode == "avoid" {
                    for id in &ids {
                        storage.avoid_memory(*id, Some("пользователь: не использовать")).map_err(|e| e.to_string())?;
                    }
                    return Ok(format!(
                        "Помечено «не использовать» (avoid), записи остались в истории:\n{listing}"
                    ));
                }
                for id in &ids {
                    storage.delete_memory(*id, Some("memory_forget")).map_err(|e| e.to_string())?;
                }
                let id_list = ids.iter().map(|id| format!("#{id}")).collect::<Vec<_>>().join(", ");
                Ok(format!("Удалено из памяти: {id_list}\n{listing}"))
            }
            "memory_feedback" => {
                let id = args.get("id").and_then(Value::as_i64).ok_or("id обязателен")?;
                let verdict = args.get("verdict").and_then(Value::as_str).ok_or("verdict обязателен")?;
                let replacement = args.get("replacement").and_then(Value::as_str);
                let record = MemoryService::feedback(storage, id, verdict, replacement).map_err(|e| e.to_string())?;
                Ok(format!("память #{}: trust={} content={}", record.id, record.trust, record.content))
            }
            "memory_stats" => Ok(MemoryService::stats(storage).map_err(|e| e.to_string())?.to_string()),
            "history_search" => {
                let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20).min(50) as i64;
                let messages = if query.trim().is_empty() { Vec::new() } else { storage.search_messages(query, limit).map_err(|e| e.to_string())? };
                Ok(messages.into_iter().map(|m| format!("#{} [{}] {}", m.id, m.role, m.text.chars().take(300).collect::<String>())).collect::<Vec<_>>().join("\n"))
            }
            "artifact_read" => {
                let id = args.get("id").and_then(Value::as_str).ok_or("id обязателен")?;
                let artifact = storage.get_artifact(id).map_err(|e| e.to_string())?.ok_or("артефакт не найден")?;
                let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(8000).min(32_000) as usize;
                let text = std::fs::read_to_string(&artifact.stored_path).map_err(|e| e.to_string())?;
                Ok(text.chars().skip(offset).take(limit).collect())
            }
            "secret_save" => {
                let alias = args.get("alias").and_then(Value::as_str).ok_or("alias обязателен")?;
                let value = args.get("value").and_then(Value::as_str).ok_or("value обязателен")?;
                let note = args.get("note").and_then(Value::as_str);
                storage.save_secret(alias, value, note).map_err(|e| e.to_string())?;
                Ok(format!("секрет «{alias}» сохранён (значение не записано в журнал)"))
            }
            "secret_get" => {
                let alias = args.get("alias").and_then(Value::as_str).ok_or("alias обязателен")?;
                let reveal = args.get("reveal").and_then(Value::as_bool).unwrap_or(false);
                if reveal {
                    Ok(storage.get_secret(alias).map_err(|e| e.to_string())?.unwrap_or_else(|| "секрет не найден".into()))
                } else {
                    let masked = storage.list_secrets_masked().map_err(|e| e.to_string())?;
                    Ok(masked.into_iter().find(|item| item.alias.eq_ignore_ascii_case(alias)).map(|item| format!("{} = {}", item.alias, item.masked)).unwrap_or_else(|| "секрет не найден".into()))
                }
            }
            "secret_search" => {
                let query = args.get("query").and_then(Value::as_str).unwrap_or("").to_lowercase();
                let masked = storage.list_secrets_masked().map_err(|e| e.to_string())?;
                let hits: Vec<String> = masked.into_iter()
                    .filter(|item| item.alias.to_lowercase().contains(&query) || item.note.as_deref().unwrap_or("").to_lowercase().contains(&query))
                    .map(|item| format!("{} = {} {}", item.alias, item.masked, item.note.unwrap_or_default())).collect();
                Ok(if hits.is_empty() { "секреты не найдены".into() } else { hits.join("\n") })
            }
            "schedule_add" => {
                let title = args.get("title").and_then(Value::as_str).ok_or("title обязателен")?;
                let prompt = args.get("prompt").and_then(Value::as_str).ok_or("prompt обязателен")?;
                let raw_at = args.get("at").and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .or_else(|| args.get("fires_at").and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty()))
                    .map(str::to_string);
                let interval = match (args.get("interval_minutes").and_then(Value::as_i64), raw_at.is_some()) {
                    (Some(value), _) => value,
                    (None, true) => 0,
                    (None, false) => 1440,
                };
                let kind = args.get("kind").and_then(Value::as_str).unwrap_or("action");
                let missed_policy = args.get("missed_policy").and_then(Value::as_str).unwrap_or("skip");
                let workspace = args.get("workspace").and_then(Value::as_str)
                    .map(str::to_string)
                    .filter(|value| !value.trim().is_empty())
                    .or_else(|| Some(self.workspace.to_string_lossy().into_owned()));
                let schedule = crate::scheduler::SchedulerService::add(storage, ScheduleInput {
                    title: title.to_string(),
                    prompt: prompt.to_string(),
                    interval_minutes: interval,
                    next_run_at: String::new(),
                    fires_at: raw_at,
                    kind: kind.to_string(),
                    workspace,
                    missed_policy: missed_policy.to_string(),
                }).map_err(|e| e.to_string())?;
                if schedule.interval_minutes == 0 {
                    Ok(format!(
                        "Одноразовая задача #{} «{}» на {}.",
                        schedule.id,
                        schedule.title,
                        schedule.fires_at.as_deref().unwrap_or(&schedule.next_run_at)
                    ))
                } else {
                    Ok(format!(
                        "Расписание #{} создано: «{}», каждые {} мин, первое {}.",
                        schedule.id, schedule.title, schedule.interval_minutes, schedule.next_run_at
                    ))
                }
            }
            "schedule_list" => {
                let items = storage.list_schedules().map_err(|e| e.to_string())?;
                Ok(items.into_iter().map(|s| {
                    let fires = s.fires_at.as_deref().unwrap_or("—");
                    let workspace = s.workspace.as_deref().map(|value| format!(" · workspace: {value}")).unwrap_or_default();
                    format!(
                        "#{} «{}» · каждые {} мин · next {} · fires_at: {} · missed_policy: {} · enabled: {} · kind: {}{}",
                        s.id,
                        s.title,
                        s.interval_minutes,
                        s.next_run_at,
                        fires,
                        s.missed_policy,
                        if s.enabled { "вкл" } else { "выкл" },
                        s.kind,
                        workspace
                    )
                }).collect::<Vec<_>>().join("\n"))
            }
            "schedule_remove" => {
                let id = args.get("id").and_then(Value::as_i64).ok_or("id обязателен")?;
                storage.remove_schedule(id).map_err(|e| e.to_string())?;
                Ok(format!("расписание #{id} удалено"))
            }
            "skill_list" => {
                let mut names = HashSet::new();
                for root in [
                    self.data_dir.join("config/skills"),
                    self.workspace.join(".agents/skills"),
                    self.workspace.join(".claude/skills"),
                ] {
                    if let Ok(entries) = std::fs::read_dir(&root) {
                        for entry in entries.flatten() {
                            if entry.path().join("SKILL.md").exists() {
                                names.insert(entry.file_name().to_string_lossy().to_string());
                            }
                        }
                    }
                }
                let mut sorted: Vec<String> = names.into_iter().collect();
                sorted.sort();
                Ok(if sorted.is_empty() { "скиллы не установлены".into() } else { sorted.join("\n") })
            }
            "skill_read" => {
                let name = args.get("name").and_then(Value::as_str).ok_or("name обязателен")?;
                let file = args.get("file").and_then(Value::as_str);
                let text = crate::services::SkillsService::read_for_workspace(
                    &self.data_dir,
                    &self.workspace,
                    name,
                    file,
                )?;
                let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                let max = 12_000usize;
                let chars: Vec<char> = text.chars().collect();
                let body: String = chars.iter().skip(offset).take(max).collect();
                if offset + max < chars.len() {
                    Ok(format!("{body}\n[обрезано: продолжение offset={}]", offset + max))
                } else {
                    Ok(body)
                }
            }
            "ask" => {
                let question = args.get("question").and_then(Value::as_str).map(str::trim).unwrap_or("");
                if question.is_empty() {
                    return Err("question обязателен".into());
                }
                let Some(bridge) = self.ask.clone() else {
                    return Err("Интерактивный вопрос недоступен в фоновом запуске (нет окна чата).".into());
                };
                let Some(emit) = bridge.emit.clone() else {
                    return Err("Интерактивный вопрос недоступен в фоновом запуске (нет окна чата).".into());
                };
                let id = crate::storage::repo::uuid_like();
                let options: Vec<Value> = args
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| {
                                if let Some(label) = item.as_str() {
                                    return Some(json!({"label": label, "description": "", "recommended": false}));
                                }
                                let label = item.get("label").and_then(Value::as_str)?.trim();
                                if label.is_empty() { return None; }
                                Some(json!({
                                    "label": label,
                                    "description": item.get("description").and_then(Value::as_str).unwrap_or(""),
                                    "recommended": item.get("recommended").and_then(Value::as_bool).unwrap_or(false),
                                }))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let payload = json!({
                    "id": id,
                    "header": args.get("header").and_then(Value::as_str).unwrap_or("Уточнение"),
                    "question": question,
                    "options": options,
                    "multiple": args.get("multiple").and_then(Value::as_bool).unwrap_or(false),
                    "allow_custom": args.get("allow_custom").and_then(Value::as_bool).unwrap_or(options_is_empty(args)),
                });
                let (sender, receiver) = tokio::sync::oneshot::channel();
                bridge.pending.lock().await.insert(id.clone(), sender);
                emit(payload);
                let answer = match tokio::time::timeout(Duration::from_secs(900), receiver).await {
                    Ok(Ok(value)) => value,
                    Ok(Err(_)) => {
                        bridge.pending.lock().await.remove(&id);
                        return Err("Пользователь закрыл вопрос без ответа.".into());
                    }
                    Err(_) => {
                        bridge.pending.lock().await.remove(&id);
                        return Err("Пользователь не ответил за 15 минут.".into());
                    }
                };
                if answer.get("cancelled").and_then(Value::as_bool).unwrap_or(false) {
                    return Err("Пользователь отменил ответ.".into());
                }
                let mut parts = Vec::new();
                if let Some(selected) = answer.get("selected").and_then(Value::as_array) {
                    let labels: Vec<String> = selected
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string)
                        .collect();
                    if !labels.is_empty() {
                        parts.push(format!("выбор: {}", labels.join(", ")));
                    }
                }
                if let Some(text) = answer.get("text").and_then(Value::as_str).map(str::trim).filter(|value| !value.is_empty()) {
                    parts.push(format!("текст: {text}"));
                }
                if parts.is_empty() {
                    return Err("Пользователь не дал ответа.".into());
                }
                Ok(format!("Ответ пользователя: {}", parts.join("; ")))
            }
            "learn" => {
                let memory = args.get("memory").and_then(Value::as_str).map(str::trim).unwrap_or("");
                if memory.is_empty() {
                    return Err("memory обязателен".into());
                }
                let cleaned = crate::audit::redact_free_text(memory);
                let cleaned: String = cleaned.chars().take(2_000).collect();
                if cleaned.contains("<redacted>") {
                    return Err("В уроке есть секрет; сохрани его через secret_save и убери из текста.".into());
                }
                let before = storage.list_memories(true).map(|items| items.len()).unwrap_or(0);
                let mut input = MemoryInput::new(cleaned.clone());
                input.kind = "lesson".into();
                input.area = "lessons".into();
                input.source = Some("learn".into());
                input.importance = 2;
                input.tags = "[\"learn\"]".into();
                if let Some(context) = args.get("context").and_then(Value::as_str).map(str::trim).filter(|value| !value.is_empty()) {
                    input.quote = Some(crate::audit::redact_free_text(context).chars().take(400).collect());
                }
                let record = storage.add_memory(input).map_err(|e| e.to_string())?;
                if let Some(embedder) = self.embedder.as_deref() {
                    let _ = EmbeddingsService::index_memory(storage, embedder, record.id, &record.content);
                }
                let after = storage.list_memories(true).map(|items| items.len()).unwrap_or(before);
                let mut reply = if after > before {
                    format!("Урок сохранён: #{}.", record.id)
                } else {
                    format!("Такой урок уже есть: #{}.", record.id)
                };
                if let Some(skill) = args.get("skill").and_then(Value::as_object) {
                    let action = skill.get("action").and_then(Value::as_str).unwrap_or("create");
                    let name = skill.get("name").and_then(Value::as_str).ok_or("skill.name обязателен")?;
                    let description = skill.get("description").and_then(Value::as_str).ok_or("skill.description обязателен")?;
                    let body = skill.get("body").and_then(Value::as_str).ok_or("skill.body обязателен")?;
                    let dir = self.data_dir.join("config/learned-skills");
                    let exists = dir.join(format!("{name}.json")).exists();
                    match action {
                        "create" if exists => {
                            return Ok(format!("{reply} Навык «{name}» уже существует; для изменения используй action=update."));
                        }
                        "update" if !exists => {
                            return Ok(format!("{reply} Навык «{name}» не найден; для создания используй action=create."));
                        }
                        "create" | "update" => {}
                        other => return Err(format!("skill.action: create | update (получено {other})")),
                    }
                    let result = portable::learned_skills(
                        &self.data_dir,
                        storage,
                        &json!({
                            "action": "save",
                            "name": name,
                            "description": description,
                            "body": body,
                            "source_message_id": args.get("context").and_then(Value::as_str).unwrap_or("learn"),
                        }),
                    )?;
                    reply.push(' ');
                    reply.push_str(&result);
                }
                Ok(reply)
            }
            "skill_remove" => {
                let name = args.get("name").and_then(Value::as_str).ok_or("name обязателен")?;
                let path = self.data_dir.join("config/skills").join(name);
                if !path.exists() { return Err("скилл не найден".into()); }
                std::fs::remove_dir_all(&path).map_err(|e| e.to_string())?;
                Ok(format!("скилл {name} удалён"))
            }
            "skill_install" => {
                let source = args.get("source").and_then(Value::as_str).ok_or("source обязателен")?;
                let target = self.data_dir.join("config/skills");
                std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
                if source.starts_with("http://") || source.starts_with("https://") {
                    let text = crate::services::http_client(30)?
                        .get(source).header("User-Agent", "HARNESS-S-Tauri/0.1").send().await.map_err(|e| e.to_string())?
                        .error_for_status().map_err(|e| e.to_string())?.text().await.map_err(|e| e.to_string())?;
                    if args.get("confirm").and_then(Value::as_bool) != Some(true) {
                        return Ok(format!("Превью скилла с {source} ({} символов):\n{}\n\nДля установки повтори вызов с confirm: true.", text.chars().count(), text.chars().take(1200).collect::<String>()));
                    }
                    let slug = source.trim_end_matches('/').rsplit('/').next().unwrap_or("remote-skill").trim_end_matches(".md").trim_end_matches("SKILL");
                    let name: String = slug.chars().map(|ch| if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' { ch.to_ascii_lowercase() } else { '-' }).collect();
                    let name = if name.is_empty() { "remote-skill".to_string() } else { name };
                    let dir = target.join(&name);
                    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                    std::fs::write(dir.join("SKILL.md"), text).map_err(|e| e.to_string())?;
                    return Ok(format!("скилл установлен из URL: {} ({})", name, dir.display()));
                }
                let src = Path::new(source);
                if src.is_dir() {
                    let name = src.file_name().ok_or("нет имени папки")?;
                    let dest = target.join(name);
                    copy_dir(src, &dest).map_err(|e| e.to_string())?;
                    Ok(format!("скилл установлен: {}", dest.display()))
                } else if src.is_file() {
                    let parent = src.parent().ok_or("нет папки скилла")?;
                    let name = parent.file_name().ok_or("нет имени скилла")?;
                    let dest = target.join(name);
                    copy_dir(parent, &dest).map_err(|e| e.to_string())?;
                    Ok(format!("скилл установлен: {}", dest.display()))
                } else { Err("источник скилла не найден".into()) }
            }
            "skill_learn" => portable::learned_skills(&self.data_dir, storage, args),
            "mcp_list" => {
                let servers = crate::services::mcp_client::servers(&self.data_dir)?;
                if servers.is_empty() { return Ok("MCP-серверы не настроены".into()); }
                Ok(servers.iter().map(|server| {
                    let name = server.get("name").and_then(Value::as_str).unwrap_or("?");
                    let transport = server.get("transport").and_then(Value::as_str).unwrap_or("stdio");
                    let exposure = server.get("exposure").and_then(Value::as_str).unwrap_or("deferred");
                    format!("{name} · {transport} · {exposure}")
                }).collect::<Vec<_>>().join("\n"))
            }
            "mcp_tools" => {
                let servers = crate::services::mcp_client::servers(&self.data_dir)?;
                let server_name = args.get("server").and_then(Value::as_str);
                let tool_name = args.get("tool").and_then(Value::as_str);
                if let Some(server_name) = server_name {
                    let server = crate::services::mcp_client::find(&servers, server_name).ok_or("MCP-сервер не найден")?;
                    let tools = crate::services::mcp_client::list_tools(server).await?;
                    if let Some(tool_name) = tool_name {
                        let tool = tools.iter().find(|tool| tool.get("name").and_then(Value::as_str) == Some(tool_name))
                            .ok_or("MCP-инструмент не найден")?;
                        return Ok(serde_json::to_string_pretty(tool).unwrap_or_default());
                    }
                    return Ok(tools.iter().map(|tool| {
                        format!("{} — {}", tool.get("name").and_then(Value::as_str).unwrap_or("?"),
                            tool.get("description").and_then(Value::as_str).unwrap_or(""))
                    }).collect::<Vec<_>>().join("\n"));
                }
                let mut lines = Vec::new();
                for server in &servers {
                    let name = server.get("name").and_then(Value::as_str).unwrap_or("?");
                    match crate::services::mcp_client::list_tools(server).await {
                        Ok(tools) => {
                            lines.push(format!("[{name}]"));
                            for tool in tools {
                                lines.push(format!("  {} — {}", tool.get("name").and_then(Value::as_str).unwrap_or("?"),
                                    tool.get("description").and_then(Value::as_str).unwrap_or("")));
                            }
                        }
                        Err(error) => lines.push(format!("[{name}] ошибка: {error}")),
                    }
                }
                Ok(lines.join("\n"))
            }
            _ if name.starts_with("mcp__") => {
                let rest = &name["mcp__".len()..];
                let (server_name, tool_name) = rest.split_once("__").ok_or("имя MCP-инструмента: mcp__<server>__<tool>")?;
                let servers = crate::services::mcp_client::servers(&self.data_dir)?;
                let server = crate::services::mcp_client::find(&servers, server_name).ok_or("MCP-сервер не найден")?;
                crate::services::mcp_client::call_tool(server, tool_name, args.clone()).await
            }
            "webfetch" => {
                let url = args.get("url").and_then(Value::as_str).ok_or("url обязателен")?;
                let max = args.get("max_chars").or_else(|| args.get("limit")).and_then(Value::as_u64).unwrap_or(30_000) as usize;
                let response = crate::services::http_client(30)?
                    .get(url).header("User-Agent", "HARNESS-S-Tauri/0.1").send().await.map_err(|e| e.to_string())?;
                let final_url = response.url().to_string();
                let status = response.status();
                let html = response.text().await.map_err(|e| e.to_string())?;
                let body: String = html.chars().take(max).collect();
                if !status.is_success() {
                    return Err(format!("HTTP {}: {}", status.as_u16(), body.chars().take(400).collect::<String>()));
                }
                let mut output = body;
                if args.get("remember").and_then(Value::as_bool) == Some(true) {
                    let title = Regex::new(r"(?is)<title[^>]*>(.*?)</title>").ok()
                        .and_then(|regex| regex.captures(&html))
                        .map(|caps| portable::decode_entities(caps[1].trim()))
                        .filter(|value| !value.is_empty());
                    let plain = portable::html_to_text(&html);
                    let statement = args.get("statement").and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| title.clone())
                        .unwrap_or_else(|| plain.chars().take(400).collect());
                    let kind = args.get("kind").and_then(Value::as_str).unwrap_or("general");
                    let hash = crate::storage::sha256_hex(plain.as_bytes());
                    let id = storage.save_knowledge_observation(
                        args.get("query").and_then(Value::as_str),
                        kind,
                        &statement,
                        url,
                        Some(&final_url),
                        title.as_deref(),
                        None,
                        Some(&plain.chars().take(600).collect::<String>()),
                        &hash,
                        "user",
                        None,
                    ).map_err(|error| error.to_string())?;
                    output = format!(
                        "[источник] url={final_url} title={} kind={kind} observation={id}\n\n{output}",
                        title.as_deref().unwrap_or("без заголовка")
                    );
                }
                Ok(output)
            }
            "websearch" => {
                let query = args.get("query").and_then(Value::as_str).ok_or("query обязателен")?;
                let url = format!("https://html.duckduckgo.com/html/?q={}", urlencode(query));
                let html = crate::services::http_client(30)?
                    .get(&url).header("User-Agent", "Mozilla/5.0 HARNESS-S").send().await.map_err(|e| e.to_string())?
                    .text().await.map_err(|e| e.to_string())?;
                let regex = Regex::new(r#"result__a[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#).map_err(|e| e.to_string())?;
                let strip_tags = Regex::new("<[^>]+>").unwrap();
                let mut results = Vec::new();
                for capture in regex.captures_iter(&html).take(8) {
                    let link = capture.get(1).map(|m| m.as_str()).unwrap_or("");
                    let title = strip_tags.replace_all(capture.get(2).map(|m| m.as_str()).unwrap_or(""), "").to_string();
                    results.push(format!("- {title}\n  {link}"));
                }
                Ok(if results.is_empty() { "поиск не вернул результатов".into() } else { results.join("\n") })
            }
            "screenshot" => platform::current().screenshot(args).map_err(|e| e.to_string()),
            "ocr" => platform::current().ocr(args).map_err(|e| e.to_string()),
            "doc_read" => portable::doc_read(&self.path(args, "path"), args),
            "doc_write" => {
                let content = if let Some(inline) = args.get("content").and_then(Value::as_str) {
                    inline.to_string()
                } else if let Some(source) = args.get("source").and_then(Value::as_str) {
                    let source_path = if Path::new(source).is_absolute() { PathBuf::from(source) } else { self.workspace.join(source) };
                    std::fs::read_to_string(source_path).map_err(|e| e.to_string())?
                } else {
                    return Err("Нужен content (markdown) или source (путь к .md)".into());
                };
                if crate::safety::TruncationGuard::is_placeholder(&content) {
                    return Err(crate::safety::TruncationGuard::warning(&content));
                }
                let path = self.path(args, "path");
                self.snapshot_file(storage, &path)?;
                portable::doc_write(&path, &content)
            }
            "image_read" => portable::image_read(&self.path(args, "path"), args, &self.data_dir.join("artifacts")),
            "browser" => self.browser.execute_with_data_dir(args, &self.data_dir).await,
            "ui" => platform::current().ui(action, args).map_err(|e| e.to_string()),
            "mouse" => platform::current().mouse(action, args).map_err(|e| e.to_string()),
            "keyboard" => platform::current().keyboard(action, args).map_err(|e| e.to_string()),
            "clipboard" => platform::current().clipboard(action, args.get("text").and_then(Value::as_str)).map_err(|e| e.to_string()),
            "apps" => platform::current().apps(action, args).map_err(|e| e.to_string()),
            "windows" => platform::current().windows(action, args).map_err(|e| e.to_string()),
            "display" => platform::current().display(action, args).map_err(|e| e.to_string()),
            "power" => platform::current().power(action, args).map_err(|e| e.to_string()),
            "network" => {
                let mut effective = args.clone();
                if action == "http"
                    && let Some(alias) = args.get("secret_alias").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
                {
                    if args.get("confirm").and_then(Value::as_bool) != Some(true) {
                        return Err("network http: secret_alias требует confirm: true".into());
                    }
                    let secret_host = args.get("secret_host").and_then(Value::as_str).map(str::trim)
                        .ok_or("network http: secret_host обязателен при secret_alias")?;
                    let url = args.get("url").and_then(Value::as_str).ok_or("network http: url обязателен")?;
                    let host = url.split_once("://").and_then(|(_, rest)| rest.split('/').next())
                        .map(|authority| authority.rsplit('@').next().unwrap_or(authority))
                        .map(|host_port| {
                            if let Some(rest) = host_port.strip_prefix('[') {
                                rest.split(']').next().unwrap_or("").to_string()
                            } else {
                                host_port.split(':').next().unwrap_or("").to_string()
                            }
                        })
                        .unwrap_or_default();
                    if !host.eq_ignore_ascii_case(secret_host) {
                        return Err(format!(
                            "network http: secret_alias можно отправить только на host «{secret_host}», а url указывает на «{host}»"
                        ));
                    }
                    let secret = storage.get_secret(alias).map_err(|e| e.to_string())?
                        .ok_or_else(|| format!("секрет «{alias}» не найден"))?;
                    let header = args.get("secret_header").and_then(Value::as_str).unwrap_or("Authorization");
                    let prefix = args.get("secret_prefix").and_then(Value::as_str).unwrap_or("");
                    effective["_secret_header_name"] = json!(header);
                    effective["_secret_header_value"] = json!(format!("{prefix}{secret}"));
                }
                platform::current().network(action, &effective).map_err(|e| e.to_string())
            }
            "notify" => platform::current().notify_action(action, args).map_err(|e| e.to_string()),
            "spotlight" => platform::current().file_index_search(
                args.get("query").and_then(Value::as_str).unwrap_or(""),
                args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize,
                args.get("scope").and_then(Value::as_str).unwrap_or("home"),
            ).map_err(|e| e.to_string()),
            "launchd" => platform::current().autostart(action, args).map_err(|e| e.to_string()),
            "shortcut" => platform::current().shortcut(action, args).map_err(|e| e.to_string()),
            "app_script" => {
                let lang = args.get("language").and_then(Value::as_str).unwrap_or("applescript");
                let source = args.get("source").or_else(|| args.get("name")).and_then(Value::as_str).unwrap_or("");
                platform::current().script(lang, source).map_err(|e| e.to_string())
            }
            "permissions" => platform::current().permissions().map_err(|e| e.to_string()),
            "system" => platform::current().system_report_with(args).map_err(|e| e.to_string()),
            "workspace" => match action {
                "get" | "" => Ok(self.workspace.display().to_string()),
                "set" => {
                    let raw = args.get("path").and_then(Value::as_str).ok_or("path обязателен")?;
                    self.workspace = PathBuf::from(raw);
                    Ok(format!("рабочая папка: {}", self.workspace.display()))
                }
                other => Err(format!("workspace: действие {other}")),
            },
            "settings" => match action {
                "get" => Ok(storage.get_state("settings").map_err(|e| e.to_string())?.unwrap_or_else(|| "{}".into())),
                "set" => {
                    let key = args.get("key").and_then(Value::as_str).ok_or("key обязателен")?;
                    let value = args.get("value").map(|v| v.to_string()).unwrap_or_default();
                    storage.set_state(&format!("settings.{key}"), &value).map_err(|e| e.to_string())?;
                    Ok(format!("настройка {key} сохранена"))
                }
                other => Err(format!("settings: действие {other}")),
            },
            "process" => {
                let logs_dir = self.data_dir.join("logs/procs");
                std::fs::create_dir_all(&logs_dir).map_err(|e| e.to_string())?;
                match action {
                    "run" => {
                        let command = args.get("command").and_then(Value::as_str).ok_or("command обязателен")?;
                        let cwd = args.get("cwd").and_then(Value::as_str).map(PathBuf::from).unwrap_or_else(|| self.workspace.clone());
                        let pid = std::process::id() as u64 + self.processes.len() as u64 + 1;
                        let id = format!("p{pid}");
                        let log_path = logs_dir.join(format!("{id}.log"));
                        let file = std::fs::File::create(&log_path).map_err(|e| e.to_string())?;
                        let err_file = file.try_clone().map_err(|e| e.to_string())?;
                        let child = shell_std_command(command).current_dir(&cwd)
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::from(file))
                            .stderr(std::process::Stdio::from(err_file))
                            .spawn().map_err(|e| e.to_string())?;
                        let real_pid = child.id();
                        let id = format!("p{real_pid}");
                        let _ = std::fs::rename(logs_dir.join(format!("p{pid}.log")), logs_dir.join(format!("{id}.log")));
                        self.processes.insert(id.clone(), child);
                        Ok(format!("запущен процесс id={id} pid={real_pid}, лог: {}", logs_dir.join(format!("{id}.log")).display()))
                    }
                    "list" => {
                        if self.processes.is_empty() { return Ok("фоновых процессов нет".into()); }
                        let mut lines = Vec::new();
                        for (id, child) in self.processes.iter_mut() {
                            let status = match child.try_wait() {
                                Ok(Some(status)) => format!("завершён ({status})"),
                                Ok(None) => "работает".into(),
                                Err(error) => format!("ошибка: {error}"),
                            };
                            lines.push(format!("{id} pid={} {status}", child.id()));
                        }
                        Ok(lines.join("\n"))
                    }
                    "logs" => {
                        let id = args.get("id").and_then(Value::as_str).ok_or("id обязателен")?;
                        let text = std::fs::read_to_string(logs_dir.join(format!("{id}.log"))).unwrap_or_default();
                        let lines: Vec<&str> = text.lines().collect();
                        let count = args.get("lines").and_then(Value::as_u64).unwrap_or(50) as usize;
                        let filter = args.get("filter").and_then(Value::as_str);
                        let filtered: Vec<&str> = lines.iter().copied().filter(|line| filter.map(|f| line.contains(f)).unwrap_or(true)).collect();
                        let start = filtered.len().saturating_sub(count);
                        Ok(filtered[start..].join("\n"))
                    }
                    "wait" => {
                        let id = args.get("id").and_then(Value::as_str).ok_or("id обязателен")?;
                        let timeout = args.get("timeout_ms").and_then(Value::as_u64).unwrap_or(30_000);
                        let child = self.processes.get_mut(id).ok_or("процесс не найден")?;
                        let start = std::time::Instant::now();
                        loop {
                            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                                return Ok(format!("{id} завершён: {status}"));
                            }
                            if start.elapsed().as_millis() as u64 >= timeout { return Ok(format!("{id} ещё работает (таймаут {timeout} мс)")); }
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                    "stop" | "kill_tree" => {
                        let id = args.get("id").and_then(Value::as_str).ok_or("id обязателен")?;
                        if let Some(child) = self.processes.get_mut(id) {
                            let _ = child.kill();
                            let status = child.wait().map_err(|e| e.to_string())?;
                            return Ok(format!("{id} остановлен: {status}"));
                        }
                        if let Some(pid) = args.get("pid").and_then(Value::as_u64) {
                            return portable::kill_pid(pid as u32).map(|_| format!("сигнал отправлен pid={pid}"));
                        }
                        Err("процесс не найден (нужен id из run или pid)".into())
                    }
                    "info" | "signal" => {
                        let id = args.get("id").and_then(Value::as_str);
                        let pid = args.get("pid").and_then(Value::as_u64);
                        if let Some(id) = id {
                            let child = self.processes.get_mut(id).ok_or("процесс не найден")?;
                            let state = match child.try_wait().map_err(|e| e.to_string())? { Some(status) => format!("завершён ({status})"), None => "работает".into() };
                            return Ok(format!("{id} pid={} {state}", child.id()));
                        }
                        if let Some(pid) = pid {
                            if action == "signal" { portable::kill_pid(pid as u32)?; return Ok(format!("сигнал отправлен pid={pid}")); }
                            return Ok(format!("pid={pid} (внешний процесс; доступен signal/kill_tree по pid)"));
                        }
                        Err("нужен id или pid".into())
                    }
                    "ps" => {
                        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
                        let filter = args.get("filter").and_then(Value::as_str).map(str::to_lowercase);
                        #[cfg(windows)]
                        let mut process = { let mut c = tokio::process::Command::new("tasklist"); c.args(["/FO", "CSV"]); c };
                        #[cfg(not(windows))]
                        let mut process = { let mut c = tokio::process::Command::new("ps"); c.args(["-axo", "pid,rss,comm"]); c };
                        let output = process.output().await.map_err(|e| e.to_string())?;
                        let lines = String::from_utf8_lossy(&output.stdout);
                        let rows: Vec<&str> = lines.lines().filter(|line| filter.as_ref().map(|f| line.to_lowercase().contains(f)).unwrap_or(true)).take(limit).collect();
                        Ok(rows.join("\n"))
                    }
                    other => Err(format!("process: неизвестное действие {other}")),
                }
            }
            "watch" => {
                let path = self.path(args, "path");
                let meta = std::fs::metadata(&path).map_err(|e| e.to_string())?;
                Ok(format!("{}: изменён {:?}, размер {} б", path.display(), meta.modified().ok(), meta.len()))
            }
            "app_logs" => app_logs(&self.data_dir, args),
            "activity" => activity_tool(storage, &self.data_dir, args),
            "observe" => {
                let file = self.data_dir.join("logs/ui_actions.log");
                Ok(std::fs::read_to_string(file).unwrap_or_else(|_| "журнал наблюдений пуст".into()))
            }
            "knowledge_lookup" => {
                let query = args.get("query").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
                let kind = args.get("kind").and_then(Value::as_str);
                let url_filter = args.get("url").and_then(Value::as_str);
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(8).clamp(1, 20) as usize;
                let mut stmt = storage.conn.prepare(
                    "SELECT id, kind, statement, url, title, retrieved_at, published_at, quote,
                            ttl_seconds, revision_of
                     FROM knowledge_observations ORDER BY retrieved_at DESC LIMIT 500",
                ).map_err(|e| e.to_string())?;
                let rows = stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?, row.get::<_, Option<String>>(4)?,
                        row.get::<_, String>(5)?, row.get::<_, Option<String>>(6)?,
                        row.get::<_, Option<String>>(7)?, row.get::<_, i64>(8)?,
                        row.get::<_, Option<String>>(9)?,
                    ))
                }).map_err(|e| e.to_string())?;
                let now_epoch = crate::storage::now_epoch_seconds();
                let mut out = Vec::new();
                for row in rows.flatten() {
                    let (id, row_kind, statement, url, title, retrieved_at, published_at, quote, ttl, revision) = row;
                    if let Some(kind) = kind && row_kind != kind { continue; }
                    if let Some(url_filter) = url_filter && url != url_filter { continue; }
                    if !query.is_empty() {
                        let hay = format!("{} {} {}", statement, title.clone().unwrap_or_default(), url).to_lowercase();
                        if !hay.contains(&query) { continue; }
                    }
                    let retrieved_epoch = crate::storage::parse_iso8601(&retrieved_at).unwrap_or(0);
                    let fresh = now_epoch - retrieved_epoch <= ttl;
                    let age = if now_epoch - retrieved_epoch < 3600 { "меньше часа".to_string() } else { format!("{} ч", (now_epoch - retrieved_epoch) / 3600) };
                    let mut line = format!(
                        "#{id} [{row_kind}, {}, {age}] {statement}\n  {url}\n  published: {}",
                        if fresh { "свежо" } else { "устарело" },
                        published_at.as_deref().unwrap_or("не указана")
                    );
                    if let Some(quote) = quote { line.push_str(&format!("\n  «{}»", quote.chars().take(300).collect::<String>())); }
                    if let Some(revision) = revision { line.push_str(&format!("\n  предыдущая ревизия: #{revision}")); }
                    out.push(line);
                    if out.len() >= limit { break; }
                }
                Ok(if out.is_empty() {
                    "Сохранённых наблюдений нет. Это не доказательство, что источников не существует.".into()
                } else { out.join("\n\n") })
            }
            "trash_paths" => {
                let paths = args.get("paths").and_then(Value::as_array).ok_or("paths обязателен")?;
                let mut moved = Vec::new();
                let trash = self.data_dir.join("trash");
                std::fs::create_dir_all(&trash).map_err(|e| e.to_string())?;
                for (index, value) in paths.iter().enumerate() {
                    let Some(raw) = value.as_str() else { continue };
                    let path = if Path::new(raw).is_absolute() { PathBuf::from(raw) } else { self.workspace.join(raw) };
                    let dest = trash.join(format!("{}-{}", crate::storage::now_iso8601().replace(':', "-"), path.file_name().unwrap_or_default().to_string_lossy()));
                    std::fs::rename(&path, &dest).or_else(|_| { std::fs::copy(&path, &dest)?; std::fs::remove_file(&path) }).map_err(|e| e.to_string())?;
                    let _ = storage.add_trash(&path.to_string_lossy(), &dest.to_string_lossy());
                    moved.push(format!("{} → {}", path.display(), dest.display()));
                    let _ = index;
                }
                Ok(moved.join("\n"))
            }
            "undo_list" => {
                let mut stmt = storage.conn.prepare("SELECT id, original_path, stored_path, created_at FROM trash WHERE restored = 0 ORDER BY id DESC LIMIT 50").map_err(|e| e.to_string())?;
                let rows = stmt.query_map([], |row| Ok(format!("#{} {} ({})", row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(3)?))).map_err(|e| e.to_string())?;
                Ok(rows.flatten().collect::<Vec<_>>().join("\n"))
            }
            "restore_trashed" => {
                let id = args.get("id").and_then(Value::as_i64).ok_or("id обязателен")?;
                let row: Option<(String, String)> = storage.conn.query_row("SELECT original_path, stored_path FROM trash WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).ok();
                let (original, stored) = row.ok_or("запись корзины не найдена")?;
                if Path::new(&original).exists() { return Err("исходный путь уже занят".into()); }
                std::fs::rename(&stored, &original).map_err(|e| e.to_string())?;
                storage.restore_trash(id).map_err(|e| e.to_string())?;
                Ok(format!("восстановлено: {original}"))
            }
            "file_versions" => {
                let path = self.path(args, "path");
                let path_str = path.to_string_lossy().into_owned();
                Ok(storage.list_file_versions(&path_str).map_err(|e| e.to_string())?.into_iter().map(|v| format!("#{} {} {}", v.id, v.stored_at, v.path)).collect::<Vec<_>>().join("\n"))
            }
            "restore_version" => {
                let target = self.path(args, "path");
                let path_str = target.to_string_lossy().into_owned();
                let requested = args.get("version").and_then(Value::as_str).unwrap_or("");
                let versions = storage.list_file_versions(&path_str).map_err(|e| e.to_string())?;
                let version = versions
                    .into_iter()
                    .find(|v| v.stored_at == requested)
                    .ok_or_else(|| format!("Версия {requested} не найдена для пути {path_str}."))?;
                let dir = self.data_dir.join("versions");
                let snapshot = resolve_version_file(Some(&dir), &path_str, &version)
                    .filter(|path| path.is_file())
                    .ok_or_else(|| format!("Файл версии не найден: {}", version.stored_at))?;
                // Restoring is itself reversible: keep the current file before overwriting.
                self.snapshot_file(storage, &target)?;
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                let staged = target.with_file_name(format!(
                    ".harness-restore-{}",
                    crate::storage::repo::uuid_like()
                ));
                if let Err(error) = std::fs::copy(&snapshot, &staged) {
                    let _ = std::fs::remove_file(&staged);
                    return Err(error.to_string());
                }
                if let Err(error) = std::fs::rename(&staged, &target).or_else(|_| {
                    std::fs::copy(&staged, &target)?;
                    std::fs::remove_file(&staged)
                }) {
                    let _ = std::fs::remove_file(&staged);
                    return Err(error.to_string());
                }
                Ok(format!("восстановлено: {}", target.display()))
            }
            "files" => match action {
                "volumes" | "" => platform::current().system_report_with(&json!({"sections": ["volumes"]})).map_err(|e| e.to_string()),
                "eject" => Err("files eject: на Linux используй `udisksctl unmount -b <устройство>` (требуется confirm)".into()),
                "dmg_mount" | "dmg_unmount" | "dmg_eject" => Err(format!("files {action}: DMG на Linux не монтируется (нужен confirm и отдельный DMG-бэкенд)")),
                _ => Err(format!("files: неизвестное действие {action}")),
            },
            "contacts" | "calendar" | "share" => Err(format!("{name}: системный бэкенд macOS/Linux ещё не подключён в этом срезе")),
            _ => Err(format!("инструмент {name} зарегистрирован, но реализация для этой платформы ещё не добавлена")),
        }
    }

    async fn git(&self, storage: &mut Storage, name: &str, action: &str, args: &Value) -> Result<String, String> {
        let root = self.workspace.clone();
        let mut command = tokio::process::Command::new("git");
        command.current_dir(&root);
        match name {
            "git_status" => { command.args(["status", "--short"]); }
            "git_diff" => {
                command.arg("diff");
                if args.get("staged").and_then(Value::as_bool) == Some(true) { command.arg("--cached"); }
            }
            "git_log" => { command.args(["log", "--oneline", &format!("-{}", args.get("limit").and_then(Value::as_u64).unwrap_or(10))]); }
            "git_stash" => {
                match action {
                    "push" | "" => { command.args(["stash", "push"]); }
                    "pop" => { command.args(["stash", "pop"]); }
                    "list" => { command.args(["stash", "list"]); }
                    other => return Err(format!("git_stash: неизвестное действие {other}")),
                }
            }
            "git_commit" => {
                let message = args.get("message").and_then(Value::as_str).ok_or("message обязателен")?;
                // Snapshot files that are about to be committed into file_versions.
                for line in git_output(["status", "--porcelain"]).lines() {
                    let path = line.get(3..).unwrap_or("").trim();
                    let full = root.join(path);
                    if full.is_file() {
                        let _ = self.snapshot_file(storage, &full);
                    }
                }
                let mut add = tokio::process::Command::new("git");
                add.current_dir(&root).arg("add");
                if let Some(paths) = args.get("paths").and_then(Value::as_array) {
                    for path in paths { if let Some(path) = path.as_str() { add.arg(path); } }
                    if args.get("paths").and_then(Value::as_array).map(|a| a.is_empty()).unwrap_or(true) { add.arg("-A"); }
                } else { add.arg("-A"); }
                let out = add.output().await.map_err(|e| e.to_string())?;
                if !out.status.success() { return Err(String::from_utf8_lossy(&out.stderr).to_string()); }
                command.args(["commit", "-m", message]);
            }
            "git" => {
                match action {
                    "push" | "merge" | "reset" | "rebase" => return Err(format!("git {action}: необратимое действие вне порта требует отдельного подтверждения")),
                    other => { command.arg(other); }
                }
            }
            _ => {}
        }
        let output = command.output().await.map_err(|e| e.to_string())?;
        let mut text = String::from_utf8_lossy(&output.stdout).to_string();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        if output.status.success() { Ok(text.trim().to_string()) } else { Err(format!("git: {}", text.trim())) }
    }
}

/// Portable shell invocation: cmd.exe on Windows, POSIX sh elsewhere. Core logic never
/// names a macOS-only shell or binary.
fn shell_command(command: &str) -> tokio::process::Command {
    #[cfg(windows)]
    {
        let mut process = tokio::process::Command::new("cmd");
        process.args(["/C", command]);
        process
    }
    #[cfg(not(windows))]
    {
        let mut process = tokio::process::Command::new("sh");
        process.args(["-lc", command]);
        process
    }
}

fn shell_std_command(command: &str) -> std::process::Command {
    #[cfg(windows)]
    {
        let mut process = std::process::Command::new("cmd");
        process.args(["/C", command]);
        process
    }
    #[cfg(not(windows))]
    {
        let mut process = std::process::Command::new("sh");
        process.args(["-lc", command]);
        process
    }
}

fn git_output<const N: usize>(args: [&str; N]) -> String {
    std::process::Command::new("git").args(args).output().map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default()
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        if entry.file_type()?.is_dir() { copy_dir(&entry.path(), &dest)?; } else { std::fs::copy(entry.path(), dest)?; }
    }
    Ok(())
}

fn app_logs(data_dir: &Path, args: &Value) -> Result<String, String> {
    let directory = data_dir.join("logs");
    let names: Vec<String> = if let Some(name) = args.get("name").and_then(Value::as_str).filter(|value| !value.is_empty()) {
        vec![name.to_string()]
    } else {
        let mut names: Vec<String> = std::fs::read_dir(&directory).ok()
            .map(|entries| entries.flatten()
                .filter_map(|entry| {
                    let name = entry.file_name().to_string_lossy().to_string();
                    name.ends_with(".log").then_some(name)
                })
                .collect())
            .unwrap_or_default();
        names.sort();
        names
    };
    if names.is_empty() {
        return Ok("Логов нет.".into());
    }
    let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(200).clamp(1, 2_000) as usize;
    let level = args.get("level").and_then(Value::as_str).map(str::to_lowercase);
    let since = args.get("since").and_then(Value::as_str).and_then(audit::parse_since);
    let mut out = Vec::new();
    for name in names {
        let path = directory.join(&name);
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        for (index, line) in text.lines().enumerate() {
            if let Some(level) = &level && !line.to_lowercase().contains(level) { continue; }
            if let Some(since) = since && audit::timestamp_of_line(line) < since { continue; }
            out.push(format!("{name}:{}: {line}", index + 1));
        }
    }
    if out.is_empty() {
        return Ok("По фильтру ничего не найдено.".into());
    }
    let start = out.len().saturating_sub(limit);
    Ok(out[start..].join("\n"))
}

fn csv_field(value: &str) -> String {
    let mut text = value.to_string();
    if let Some(first) = text.chars().next()
        && ["=", "+", "-", "@", "\t", "\r"].contains(&first.to_string().as_str())
    {
        text = format!("'{text}");
    }
    if text.contains(',') || text.contains('"') || text.contains('\n') {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text
    }
}

fn activity_tool(storage: &mut Storage, data_dir: &Path, args: &Value) -> Result<String, String> {
    let action = args.get("action").and_then(Value::as_str).unwrap_or("list").to_lowercase();
    match action.as_str() {
        "list" => {
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(40).clamp(1, 500) as i64;
            let entries = storage.list_actions(limit).map_err(|error| error.to_string())?;
            if entries.is_empty() {
                return Ok("Журнал пуст.".into());
            }
            let mut lines = Vec::new();
            let mut day = String::new();
            for entry in entries.into_iter().rev() {
                let current: String = entry.at.chars().take(10).collect();
                if current != day {
                    day = current;
                    lines.push(format!("## {day}"));
                }
                let mut line = format!("#{} {} {}", entry.id, entry.tool, entry.outcome);
                if entry.prompt_tokens > 0 || entry.completion_tokens > 0 {
                    line.push_str(&format!(" tokens={}/{}", entry.prompt_tokens, entry.completion_tokens));
                }
                if entry.cost_usd > 0.0 {
                    line.push_str(&format!(" cost=${:.4}", entry.cost_usd));
                }
                line.push_str(&format!(" because={}", entry.because_kind));
                if !entry.args_summary.is_empty() {
                    line.push_str(&format!(" args={}", audit::summary(&entry.tool, &entry.args_summary)));
                }
                lines.push(line);
            }
            Ok(lines.join("\n"))
        }
        "show" => {
            let id = args.get("id").and_then(Value::as_i64).ok_or("id обязателен")?;
            let entry = storage.get_action(id).map_err(|error| error.to_string())?
                .ok_or_else(|| format!("Записи #{id} нет."))?;
            Ok(format!(
                "id: {}\nat: {}\ntool: {}\noutcome: {}\nmodel: {}\ntokens: {}/{}\ncost_usd: {:.6}\nbecause: {} «{}»\nargs: {}\nerror: {}",
                entry.id, entry.at, entry.tool, entry.outcome, entry.model,
                entry.prompt_tokens, entry.completion_tokens, entry.cost_usd,
                entry.because_kind, entry.because_quote,
                audit::summary(&entry.tool, &entry.args_summary),
                audit::scrub(entry.error.as_deref().unwrap_or(""), None, 500)
            ))
        }
        "preview" | "export" => {
            let from = args.get("from").and_then(Value::as_str).and_then(crate::storage::parse_iso8601);
            let to = args.get("to").and_then(Value::as_str).and_then(crate::storage::parse_iso8601);
            let entries = storage.list_actions(1000).map_err(|error| error.to_string())?;
            let filtered: Vec<_> = entries.into_iter().rev().filter(|entry| {
                let at = crate::storage::parse_iso8601(&entry.at).unwrap_or(0);
                from.is_none_or(|value| at >= value) && to.is_none_or(|value| at <= value)
            }).collect();
            if action == "preview" {
                let mut out = Vec::new();
                for entry in filtered.iter().take(15) {
                    out.push(csv_field(&entry.id.to_string()) + "," + &csv_field(&entry.tool) + "," +
                        &csv_field(&audit::summary(&entry.tool, &entry.args_summary)) + "," +
                        &csv_field(&audit::scrub(&entry.because_quote, None, 300)));
                }
                return Ok(if out.is_empty() { "В диапазоне записей нет.".into() } else { out.join("\n") });
            }
            let artifacts = data_dir.join("artifacts");
            std::fs::create_dir_all(&artifacts).map_err(|error| error.to_string())?;
            let path = artifacts.join(format!("actions-{}.csv", crate::storage::now_epoch_seconds()));
            let mut csv = String::from("id,session,message,step,at,tool,args,outcome,model,prompt_tokens,completion_tokens,cost_usd,because_kind,because_quote,kind,error,csv_version\n");
            for entry in filtered {
                let tool_summary = audit::summary(&entry.tool, &entry.args_summary);
                let error = audit::scrub(entry.error.as_deref().unwrap_or(""), Some(&entry.tool), 500);
                let fields = [
                    entry.id.to_string(), entry.session_id, entry.message_id, entry.step.to_string(),
                    entry.at, entry.tool, tool_summary,
                    entry.outcome, entry.model, entry.prompt_tokens.to_string(),
                    entry.completion_tokens.to_string(), format!("{:.6}", entry.cost_usd),
                    entry.because_kind, audit::scrub(&entry.because_quote, None, 300),
                    entry.kind, error, "2".into(),
                ];
                csv.push_str(&fields.iter().map(|value| csv_field(value)).collect::<Vec<_>>().join(","));
                csv.push('\n');
            }
            std::fs::write(&path, csv).map_err(|error| error.to_string())?;
            Ok(format!("CSV: {}. Перед отправкой проверь preview: старые строки могли содержать секреты.", path.display()))
        }
        "scrub" => {
            if args.get("confirm").and_then(Value::as_bool) != Some(true) {
                return Err("activity scrub требует confirm: true: старые журналы будут очищены от известных секретов.".into());
            }
            let entries = storage.list_actions(1000).map_err(|error| error.to_string())?;
            let mut changed = 0usize;
            for entry in entries {
                let args_summary = audit::summary(&entry.tool, &entry.args_summary);
                let because_quote = audit::scrub(&entry.because_quote, None, 300);
                let error = entry.error.as_ref().map(|value| audit::scrub(value, Some(&entry.tool), 500));
                if args_summary == entry.args_summary && because_quote == entry.because_quote && error == entry.error {
                    continue;
                }
                storage.conn.execute(
                    "UPDATE actions SET args_summary = ?1, because_quote = ?2, error = ?3 WHERE id = ?4",
                    rusqlite::params![args_summary, because_quote, error, entry.id],
                ).map_err(|error| error.to_string())?;
                changed += 1;
            }
            Ok(format!("Очищено строк: {changed}. CSV-копии и бэкапы нужно чистить отдельно."))
        }
        "prune" => {
            if args.get("confirm").and_then(Value::as_bool) != Some(true) {
                return Err("activity prune требует confirm: true: строки старше 30 дней удаляются из базы.".into());
            }
            let cutoff_epoch = crate::storage::now_epoch_seconds() - 30 * 86_400;
            let removed = storage.conn.execute("DELETE FROM actions WHERE at < ?1", [crate::storage::iso8601_from_epoch(cutoff_epoch)])
                .map_err(|error| error.to_string())?;
            Ok(format!("Удалено строк: {removed}. CSV-архив делай до prune."))
        }
        other => Err(format!("action: list | show | preview | scrub | export | prune (получено {other})")),
    }
}

fn find_executable(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let candidate = dir.join(format!("{name}.exe"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn display_relative(workspace: &Path, file: &Path) -> String {
    file.strip_prefix(workspace).unwrap_or(file).display().to_string()
}

fn grep_glob_matches(glob: &Option<Regex>, root: &Path, file: &Path) -> bool {
    let Some(glob) = glob else { return true };
    let name = file.file_name().map(|value| value.to_string_lossy().to_string()).unwrap_or_default();
    if glob.is_match(&name) {
        return true;
    }
    let relative = file.strip_prefix(root).unwrap_or(file).to_string_lossy().replace('\\', "/");
    glob.is_match(&relative)
}

fn grep_outline(workspace: &Path, root: &Path, glob: &Option<Regex>, limit: usize) -> Result<String, String> {
    const EXTENSIONS: &[&str] = &["swift", "php", "md", "py", "ts", "tsx", "js", "jsx", "go", "rs", "java", "kt"];
    let files: Vec<PathBuf> = if root.is_file() {
        vec![root.to_path_buf()]
    } else {
        collect_files(root, 4_000)
            .into_iter()
            .filter(|file| {
                let ext = file.extension().and_then(|value| value.to_str()).unwrap_or("").to_lowercase();
                EXTENSIONS.contains(&ext.as_str()) && grep_glob_matches(glob, root, file)
            })
            .collect()
    };
    let heading = Regex::new(r"^\s{0,3}#{1,6}\s+\S").unwrap();
    let declaration = Regex::new(
        r"^\s*(?:[a-z@]+\s+)*(func|class|struct|enum|protocol|extension|actor|function|interface|trait|namespace|def|fn|impl|type)\s+\w+",
    ).unwrap();
    let mut out = Vec::new();
    'files: for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else { continue };
        let relative = display_relative(workspace, &file);
        let mut header = false;
        for (index, line) in text.lines().enumerate() {
            if out.len() >= limit { break 'files; }
            if !heading.is_match(line) && !declaration.is_match(line) { continue; }
            if !header {
                out.push(format!("{relative}:"));
                header = true;
                if out.len() >= limit { break 'files; }
            }
            let trimmed: String = line.trim().chars().take(120).collect();
            out.push(format!("  {}: {trimmed}", index + 1));
        }
    }
    if out.is_empty() {
        return Ok("Структура не найдена.".into());
    }
    if out.len() >= limit {
        out.push("[показаны первые строки структуры; сузь path или glob]".into());
    }
    Ok(out.join("\n"))
}

#[allow(clippy::too_many_arguments)]
fn grep_fallback(
    workspace: &Path,
    root: &Path,
    pattern: &str,
    mode: &str,
    ignore_case: bool,
    literal: bool,
    glob: &Option<Regex>,
    before: usize,
    after: usize,
    limit: usize,
) -> Result<String, String> {
    let pattern = if literal { regex::escape(pattern) } else { pattern.to_string() };
    let regex = regex::RegexBuilder::new(&pattern)
        .case_insensitive(ignore_case)
        .build()
        .map_err(|error| error.to_string())?;
    let files: Vec<PathBuf> = if root.is_file() {
        vec![root.to_path_buf()]
    } else {
        collect_files(root, 8_000)
            .into_iter()
            .filter(|file| grep_glob_matches(glob, root, file))
            .collect()
    };
    if mode == "count" {
        let mut rows: Vec<(String, usize)> = Vec::new();
        for file in files {
            let Ok(text) = std::fs::read_to_string(&file) else { continue };
            let count = text.lines().filter(|line| regex.is_match(line)).count();
            if count > 0 {
                rows.push((display_relative(workspace, &file), count));
            }
        }
        if rows.is_empty() {
            return Ok("Совпадений нет.".into());
        }
        let total: usize = rows.iter().map(|(_, count)| *count).sum();
        let count_files = rows.len();
        let mut out = vec![format!("Всего: {total} в {count_files} файлах")];
        for (path, count) in rows.iter().take(limit) {
            out.push(format!("{path}: {count}"));
        }
        if count_files > limit {
            out.push(format!("[показаны {limit} из {count_files} файлов]"));
        }
        return Ok(out.join("\n"));
    }
    let mut lines = Vec::new();
    let mut truncated = false;
    'files: for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else { continue };
        let relative = display_relative(workspace, &file);
        let source: Vec<&str> = text.lines().collect();
        let mut selected: std::collections::BTreeMap<usize, &str> = std::collections::BTreeMap::new();
        for (index, line) in source.iter().enumerate() {
            if !regex.is_match(line) { continue; }
            let start = index.saturating_sub(before);
            let end = (index + after + 1).min(source.len());
            for (line_no, text) in source.iter().enumerate().take(end).skip(start) {
                selected.entry(line_no).or_insert(*text);
            }
        }
        for (index, line) in selected {
            if lines.len() >= limit {
                truncated = true;
                break 'files;
            }
            lines.push(format!("{relative}:{}:{line}", index + 1));
        }
    }
    if lines.is_empty() {
        return Ok("Совпадений нет.".into());
    }
    let mut out = lines.join("\n");
    if truncated {
        out.push_str(&format!("\n[показаны первые {limit} строк; сузь pattern или увеличь limit]"));
    }
    Ok(out)
}

async fn fs_grep(workspace: &Path, root: &Path, args: &Value) -> Result<String, String> {
    let pattern = args.get("pattern").and_then(Value::as_str).ok_or("pattern обязателен")?;
    let mode = args.get("mode").and_then(Value::as_str).unwrap_or("matches").to_lowercase();
    let ignore_case = args.get("ignore_case").and_then(Value::as_bool).unwrap_or(false);
    let literal = args.get("literal").and_then(Value::as_bool).unwrap_or(false);
    let before = args.get("before").and_then(Value::as_u64).unwrap_or(0).min(10) as usize;
    let after = args.get("after").and_then(Value::as_u64).unwrap_or(0).min(20) as usize;
    let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(100).clamp(1, 5000) as usize;
    let glob_pattern = args.get("glob").and_then(Value::as_str).map(str::trim).filter(|value| !value.is_empty());
    let glob = glob_pattern.map(glob_to_regex);
    if mode == "outline" {
        return grep_outline(workspace, root, &glob, limit);
    }
    if let Some(rg) = find_executable("rg") {
        let mut command = tokio::process::Command::new(rg);
        command.arg("--line-number").arg("--no-heading").arg("--color").arg("never");
        if ignore_case { command.arg("-i"); }
        if literal { command.arg("-F"); }
        if mode == "count" { command.arg("-c"); }
        if before > 0 { command.arg("-B").arg(before.to_string()); }
        if after > 0 { command.arg("-A").arg(after.to_string()); }
        if let Some(glob) = glob_pattern { command.arg("-g").arg(glob); }
        command.arg("-e").arg(pattern).arg(root);
        let output = match tokio::time::timeout(Duration::from_secs(30), command.output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return grep_fallback(workspace, root, pattern, &mode, ignore_case, literal, &glob, before, after, limit);
            }
            Ok(Err(error)) => return Err(format!("rg: {error}")),
            Err(_) => return Err("grep превысил таймаут 30 с".into()),
        };
        let status = output.status.code().unwrap_or(-1);
        let body = String::from_utf8_lossy(&output.stdout).to_string();
        if status == 1 || body.trim().is_empty() {
            return Ok("Совпадений нет.".into());
        }
        if status > 1 {
            let error = String::from_utf8_lossy(&output.stderr);
            return Err(format!("grep завершился с кодом {status}: {}", error.chars().take(500).collect::<String>()));
        }
        let workspace_prefix = workspace.to_string_lossy().trim_end_matches('/').to_string();
        let body = body.replace(&format!("{workspace_prefix}/"), "");
        if mode == "count" {
            let mut rows: Vec<(String, usize)> = Vec::new();
            for line in body.lines() {
                if let Some((path, count)) = line.rsplit_once(':')
                    && let Ok(count) = count.trim().parse::<usize>()
                {
                    let path = path.trim_start_matches(['.', '/', '\\']).to_string();
                    rows.push((path, count));
                }
            }
            if rows.is_empty() {
                return Ok("Совпадений нет.".into());
            }
            let total: usize = rows.iter().map(|(_, count)| *count).sum();
            let mut out = vec![format!("Всего: {total} в {} файлах", rows.len())];
            for (path, count) in rows.iter().take(limit) {
                out.push(format!("{path}: {count}"));
            }
            if rows.len() > limit {
                out.push(format!("[показаны {limit} из {} файлов]", rows.len()));
            }
            return Ok(out.join("\n"));
        }
        let mut lines: Vec<String> = body.lines().map(str::to_string).collect();
        let mut note = None;
        if lines.len() > limit {
            note = Some(format!("[показаны первые {limit} совпадений из {}; сузь pattern или увеличь limit]", lines.len()));
            lines.truncate(limit);
        }
        let mut out = lines.join("\n");
        if let Some(note) = note {
            out.push('\n');
            out.push_str(&note);
        }
        return Ok(out);
    }
    grep_fallback(workspace, root, pattern, &mode, ignore_case, literal, &glob, before, after, limit)
}

fn collect_files(root: &Path, cap: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            if out.len() >= cap { return out; }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                if [".git", "node_modules", "target", ".build", "dist", "vendor"].contains(&name.as_str()) { continue; }
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn tree(path: &Path, prefix: &str, depth: usize, out: &mut Vec<String>) {
    if depth == 0 { return; }
    let Ok(entries) = std::fs::read_dir(path) else { return };
    let mut list: Vec<_> = entries.flatten().collect();
    list.sort_by_key(|entry| entry.file_name());
    for entry in list {
        let name = entry.file_name().to_string_lossy().to_string();
        if [".git", "node_modules", "target", ".build", "dist"].contains(&name.as_str()) { continue; }
        let is_dir = entry.path().is_dir();
        out.push(format!("{prefix}{name}{}", if is_dir { "/" } else { "" }));
        if is_dir { tree(&entry.path(), &format!("{prefix}  "), depth - 1, out); }
    }
}

fn glob_to_regex(pattern: &str) -> Regex {
    let mut out = String::new();
    for ch in pattern.chars() {
        match ch {
            '*' => out.push_str("[^/]*"),
            '?' => out.push('.'),
            other => out.push_str(&regex::escape(&other.to_string())),
        }
    }
    Regex::new(&format!("^{out}$")).unwrap_or_else(|_| Regex::new("^$").unwrap())
}

fn project_overview(root: &Path) -> String {
    let mut stack = vec!["стек:".to_string()];
    if root.join("Package.swift").exists() { stack.push("- Swift Package".into()); }
    if root.join("project.yml").exists() || root.join("Harness.xcodeproj").exists() { stack.push("- XcodeGen / Xcode".into()); }
    if root.join("Cargo.toml").exists() { stack.push("- Rust / Cargo".into()); }
    if root.join("package.json").exists() { stack.push("- Node / pnpm / npm".into()); }
    if root.join("composer.json").exists() { stack.push("- PHP / Composer".into()); }
    if root.join("pyproject.toml").exists() || root.join("requirements.txt").exists() { stack.push("- Python".into()); }
    let mut commands = vec!["команды:".to_string()];
    if root.join("project.yml").exists() { commands.push("- сборка: xcodegen generate && xcodebuild -project Harness.xcodeproj -scheme Harness build".into()); }
    if root.join("Cargo.toml").exists() { commands.push("- тесты: cargo test".into()); }
    if root.join("package.json").exists() { commands.push("- фронтенд: pnpm build".into()); }
    format!("{}\n{}", stack.join("\n"), commands.join("\n"))
}

fn options_is_empty(args: &Value) -> bool {
    args.get("options")
        .and_then(Value::as_array)
        .map(|items| items.is_empty())
        .unwrap_or(true)
}

fn urlencode(text: &str) -> String {
    text.bytes().map(|b| match b {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
        other => format!("%{other:02X}"),
    }).collect()
}

// ---------- fs_read selectors, structural summary and content anchors ----------

pub fn anchor_tag(bytes: &[u8]) -> String {
    crate::storage::sha256_hex(bytes)
        .chars()
        .take(4)
        .collect::<String>()
        .to_uppercase()
}

fn normalize_expected_hash(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('#');
    let tail = trimmed.rsplit('#').next().unwrap_or(trimmed);
    tail.trim().to_uppercase()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SelectorRange {
    Bare(usize),
    Range(usize, usize),
    Open(usize),
    Count(usize, usize),
    Tail(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FsSelector {
    raw: bool,
    summary: bool,
    ranges: Vec<SelectorRange>,
}

fn parse_digits(text: &str) -> Option<usize> {
    let cleaned = text.trim().trim_start_matches(['L', 'l']);
    if cleaned.is_empty() || !cleaned.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    cleaned.parse::<usize>().ok().filter(|value| *value >= 1)
}

fn parse_range_segment(segment: &str) -> Option<SelectorRange> {
    let seg = segment.trim().to_lowercase().replace('l', "");
    if seg.is_empty() {
        return None;
    }
    if let Some((left, right)) = seg.split_once('+') {
        let start = parse_digits(left)?;
        let count = parse_digits(right)?;
        return Some(SelectorRange::Count(start, count));
    }
    if let Some((left, right)) = seg.split_once("..") {
        let start = parse_digits(left)?;
        if right.trim().is_empty() {
            return Some(SelectorRange::Open(start));
        }
        let end = parse_digits(right)?;
        if end < start {
            return None;
        }
        return Some(SelectorRange::Range(start, end));
    }
    if let Some(rest) = seg.strip_prefix('-') {
        let count = parse_digits(rest)?;
        return Some(SelectorRange::Tail(count));
    }
    if let Some((left, right)) = seg.split_once('-') {
        let start = parse_digits(left)?;
        if right.trim().is_empty() {
            return Some(SelectorRange::Open(start));
        }
        let end = parse_digits(right)?;
        if end < start {
            return None;
        }
        return Some(SelectorRange::Range(start, end));
    }
    Some(SelectorRange::Bare(parse_digits(&seg)?))
}

fn parse_fs_selector(raw: &str, workspace: &Path) -> (PathBuf, String, Option<FsSelector>) {
    let resolve = |value: &str| -> PathBuf {
        let path = Path::new(value);
        if path.is_absolute() { path.to_path_buf() } else { workspace.join(path) }
    };
    let literal = resolve(raw);
    if literal.exists() {
        return (literal, raw.to_string(), None);
    }
    let mut colon = None;
    for (index, ch) in raw.char_indices() {
        if ch == ':' && !(index == 1 && raw.as_bytes().first().map(|byte| byte.is_ascii_alphabetic()).unwrap_or(false) && raw.as_bytes().get(2) == Some(&b'\\')) {
            colon = Some(index);
            break;
        }
    }
    let Some(colon) = colon else {
        return (literal, raw.to_string(), None);
    };
    let (path_part, suffix) = raw.split_at(colon);
    if path_part.trim().is_empty() {
        return (literal, raw.to_string(), None);
    }
    let suffix = &suffix[1..];
    let mut raw_flag = false;
    let mut summary = false;
    let mut ranges = Vec::new();
    let mut recognized = false;
    for part in suffix.split(':') {
        let lower = part.trim().to_lowercase();
        if lower.is_empty() {
            return (literal, raw.to_string(), None);
        }
        if lower == "raw" {
            raw_flag = true;
            recognized = true;
        } else if lower == "summary" {
            summary = true;
            recognized = true;
        } else {
            let mut parsed_any = false;
            for segment in lower.split(',') {
                let Some(range) = parse_range_segment(segment) else {
                    return (literal, raw.to_string(), None);
                };
                ranges.push(range);
                parsed_any = true;
            }
            if parsed_any {
                recognized = true;
            }
        }
    }
    if !recognized {
        return (literal, raw.to_string(), None);
    }
    (resolve(path_part), path_part.to_string(), Some(FsSelector { raw: raw_flag, summary, ranges }))
}

const SELECTOR_OPEN_LIMIT: usize = 2_000;
const SELECTOR_TOTAL_LIMIT: usize = 20_000;

fn resolve_selector_ranges(total: usize, selector: &FsSelector) -> (Vec<(usize, usize)>, bool) {
    let mut intervals: Vec<(usize, usize)> = Vec::new();
    let mut capped = false;
    for range in &selector.ranges {
        let (start, end) = match *range {
            SelectorRange::Bare(line) => {
                if selector.raw {
                    (line, line)
                } else {
                    let end = (line + SELECTOR_OPEN_LIMIT - 1).min(total);
                    if end < total {
                        capped = true;
                    }
                    (line, end)
                }
            }
            SelectorRange::Range(start, end) => (start, end.min(total)),
            SelectorRange::Open(start) => {
                let end = (start + SELECTOR_OPEN_LIMIT - 1).min(total);
                if end < total {
                    capped = true;
                }
                (start, end)
            }
            SelectorRange::Count(start, count) => (start, (start + count.saturating_sub(1)).min(total)),
            SelectorRange::Tail(count) => {
                let start = total.saturating_sub(count).saturating_add(1);
                (start.max(1), total)
            }
        };
        if total == 0 || start > total || end < start {
            continue;
        }
        intervals.push((start, end));
    }
    intervals.sort_by_key(|(start, _)| *start);
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for interval in intervals {
        if let Some(last) = merged.last_mut()
            && interval.0 <= last.1 + 1
        {
            last.1 = last.1.max(interval.1);
            continue;
        }
        merged.push(interval);
    }
    let mut truncated = capped;
    let mut budget = SELECTOR_TOTAL_LIMIT;
    let mut limited = Vec::new();
    for (start, end) in merged {
        let count = end - start + 1;
        if budget == 0 {
            truncated = true;
            break;
        }
        if count > budget {
            limited.push((start, start + budget - 1));
            truncated = true;
            break;
        }
        budget -= count;
        limited.push((start, end));
    }
    (limited, truncated)
}

fn format_selected_lines(lines: &[&str], intervals: &[(usize, usize)], raw: bool) -> String {
    let mut out: Vec<String> = Vec::new();
    for (start, end) in intervals {
        for number in *start..=*end {
            if let Some(line) = lines.get(number - 1) {
                if raw {
                    out.push((*line).to_string());
                } else {
                    out.push(format!("{:>4}: {}", number, line));
                }
            }
        }
    }
    out.join("\n")
}

fn declaration_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.is_empty() {
        return false;
    }
    if line.starts_with('#') {
        return true;
    }
    static DECL: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r##"^(?:(?:pub(?:\([^)]*\))?|export|default|async|unsafe|static|extern(?:\s+"[^"]*")?|override|public|private|protected|internal|abstract|final|sealed)\s+)*(?:fn|function|def|class|struct|enum|trait|impl|interface|type|const|let|var|func|module|namespace|package|import|use|#include|@[A-Za-z_]\w*|CREATE\s+TABLE|SELECT)\b|^(?:export\s+)?(?:interface|type|enum)\s+\w+|^#{1,6}\s+"##)
            .unwrap()
    });
    DECL.is_match(trimmed)
}

fn structural_summary(display_path: &str, lines: &[&str], tag: &str) -> Option<String> {
    let total = lines.len();
    let mut selected: Vec<(usize, &str)> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if declaration_line(line) {
            selected.push((index + 1, *line));
            if selected.len() >= 161 {
                break;
            }
        }
    }
    if selected.len() < 3 {
        return None;
    }
    let truncated_selection = selected.len() > 160;
    if truncated_selection {
        selected.truncate(160);
    }
    let mut out = vec![
        format!("[{display_path}#{tag}]"),
        format!("[структурное саммари: {total} строк, показаны ключевые объявления; для полного текста читай диапазоны]"),
    ];
    let mut last = 0usize;
    let mut elided = 0usize;
    let mut ranges: Vec<String> = Vec::new();
    let push_gap = |from: usize, to: usize, out: &mut Vec<String>, elided: &mut usize, ranges: &mut Vec<String>| {
        if to < from {
            return;
        }
        let count = to - from + 1;
        *elided += count;
        if ranges.len() < 6 {
            ranges.push(format!("{display_path}:{from}-{to}"));
        }
        out.push(format!("… {count} строк пропущено ({from}-{to})"));
    };
    for (number, line) in &selected {
        if *number > last + 1 {
            push_gap(last + 1, number - 1, &mut out, &mut elided, &mut ranges);
        }
        let clipped: String = line.chars().take(180).collect();
        out.push(format!("{:>4}: {}", number, clipped));
        last = *number;
    }
    if last < total {
        let end = if truncated_selection { last + 1 } else { total };
        push_gap(last + 1, end, &mut out, &mut elided, &mut ranges);
    }
    if elided > 0 {
        out.push(format!(
            "[…{elided} строк не показано; перечитай диапазоны: {}]",
            ranges.join(", ")
        ));
    }
    Some(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_has_exact_exposure_split_and_eightyeight_unique_names() {
        assert_eq!(DEFINITIONS.len(), 88);
        assert_eq!(ToolRegistry::exposure_counts(), (15, 11, 64));
        let mut names: Vec<&str> = DEFINITIONS.iter().map(|d| d.name).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), 88);
        for name in ["fs_list", "bash", "memory_add", "tool_load", "mcp_tools", "ask", "learn"] {
            assert!(ToolRegistry::find(name).is_some(), "missing {name}");
        }
        let registry = ToolRegistry::new(PathBuf::from("/tmp"), PathBuf::from("/tmp"));
        assert_eq!(registry.schemas().len(), 26, "15 core + 11 normal");
    }

    #[test]
    fn all_schemas_parse_as_json_objects() {
        for schema in ToolRegistry::all_schemas() {
            assert_eq!(schema.parameters["type"], "object", "{}", schema.name);
        }
    }
}
