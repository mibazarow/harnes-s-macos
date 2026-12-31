pub mod agent;
pub mod attachments;
pub mod audit;
pub mod commands;
pub mod compaction;
pub mod context;
pub mod embeddings;
pub mod llm;
pub mod memory;
pub mod models;
pub mod platform;
pub mod prompts;
pub mod safety;
pub mod scheduler;
pub mod services;
pub mod storage;
pub mod style;
pub mod todos;
pub mod tools;

use agent::{AgentEvent, AgentLoop, CompactionCheckpoint, CompactionService};
use llm::{ProviderMessage, Role};
use memory::{MemoryService, SearchFilter};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use scheduler::SchedulerService;
use storage::repo::{MemoryInput, Message, NewMessage, Provider, ScheduleOccurrence, SubagentTask, Task};
use storage::{data_dir, database_path, now_iso8601, Storage, StorageStatus};
use tauri::Manager;
use style::StyleProfile;
use tools::ToolRegistry;

pub struct AppState {
    pub storage: Arc<tokio::sync::Mutex<Option<Storage>>>,
    pub workspace: Arc<tokio::sync::Mutex<PathBuf>>,
    pub data_dir: PathBuf,
    pub running: Arc<std::sync::atomic::AtomicBool>,
    /// Pending interactive `ask` forms keyed by request id.
    pub asks: Arc<tokio::sync::Mutex<std::collections::HashMap<String, tokio::sync::oneshot::Sender<Value>>>>,
    /// Cancel flags for one-shot subagent tasks keyed by task id.
    pub subagents: Arc<tokio::sync::Mutex<std::collections::HashMap<String, Arc<std::sync::atomic::AtomicBool>>>>,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

impl AppState {
    pub fn new() -> Self {
        let dir = data_dir();
        Self {
            storage: Arc::new(tokio::sync::Mutex::new(None)),
            workspace: Arc::new(tokio::sync::Mutex::new(services::workspace_dir(&dir))),
            data_dir: dir,
            running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            asks: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            subagents: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        }
    }

    async fn ensure_storage(&self) -> Result<tokio::sync::MutexGuard<'_, Option<Storage>>, String> {
        let mut guard = self.storage.lock().await;
        if guard.is_none() {
            let path = self.data_dir.join("database").join("harness.db");
            let storage = Storage::open(path).map_err(|error| error.to_string())?;
            // First open of this process: close chat answers left in `running`
            // by a killed process before any UI command can read them.
            match storage.recover_interrupted_messages(&now_iso8601()) {
                Ok(count) if count > 0 => eprintln!("чат: закрыто прерванных ответов: {count}"),
                Ok(_) => {}
                Err(error) => eprintln!("чат: восстановление прерванных ответов: {error}"),
            }
            match storage.recover_interrupted_subagent_tasks(&now_iso8601()) {
                Ok(count) if count > 0 => eprintln!("чат: закрыто прерванных задач субагентов: {count}"),
                Ok(_) => {}
                Err(error) => eprintln!("чат: восстановление задач субагентов: {error}"),
            }
            *guard = Some(storage);
        }
        Ok(guard)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppSettings {
    #[serde(default = "default_true")]
    pub autopilot: bool,
    #[serde(default = "default_threshold", rename = "compactionThresholdPercent")]
    pub compaction_threshold_percent: f64,
    #[serde(default = "default_font_family", rename = "fontFamily")]
    pub font_family: String,
    #[serde(default = "default_font_size", rename = "fontSize")]
    pub font_size: f64,
    #[serde(default, rename = "selectedMainModel")]
    pub selected_main_model: String,
    #[serde(default, rename = "onboarding.completed")]
    pub onboarding_completed: bool,
    #[serde(default, rename = "answerLength")]
    pub answer_length: String,
    #[serde(default)]
    pub style: StyleProfile,
    /// Model role selectors: default/smol/slow/plan/vision -> provider\u{1F}model.
    #[serde(default, rename = "modelRoles")]
    pub model_roles: std::collections::BTreeMap<String, String>,
    /// Ordered provider\u{1F}model fallbacks used on provider failures.
    #[serde(default, rename = "fallbackChain")]
    pub fallback_chain: Vec<String>,
    /// Background extraction of durable facts and project decisions.
    #[serde(default = "default_true", rename = "memoryCuration")]
    pub memory_curation: bool,
}

fn default_true() -> bool { true }
fn default_threshold() -> f64 { 85.0 }
fn default_font_family() -> String { "Nordwand Mono".into() }
fn default_font_size() -> f64 { 14.0 }

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            autopilot: true,
            compaction_threshold_percent: 85.0,
            font_family: default_font_family(),
            font_size: 14.0,
            selected_main_model: String::new(),
            onboarding_completed: true,
            answer_length: "balanced".into(),
            style: StyleProfile::default(),
            model_roles: std::collections::BTreeMap::new(),
            fallback_chain: Vec::new(),
            memory_curation: true,
        }
    }
}

impl AppSettings {
    fn path(data_dir: &Path) -> PathBuf { data_dir.join("config/settings.json") }

    fn normalized(mut self) -> Self {
        self.font_size = if self.font_size.is_finite() {
            self.font_size.clamp(11.0, 20.0)
        } else {
            14.0
        };
        self.compaction_threshold_percent = if self.compaction_threshold_percent.is_finite() {
            self.compaction_threshold_percent.clamp(10.0, 100.0)
        } else {
            85.0
        };
        self.answer_length = match self.answer_length.as_str() {
            "short" | "detailed" => self.answer_length,
            _ => "balanced".into(),
        };
        if self.font_family.trim().is_empty() {
            self.font_family = default_font_family();
        }
        self.model_roles.retain(|key, value| {
            models::ROLE_KEYS.contains(&key.as_str()) && !value.trim().is_empty()
        });
        for value in self.model_roles.values_mut() {
            *value = value.trim().to_string();
        }
        let mut seen = Vec::new();
        self.fallback_chain.retain(|value| {
            let trimmed = value.trim().to_string();
            if trimmed.is_empty() || seen.contains(&trimmed) {
                return false;
            }
            seen.push(trimmed);
            true
        });
        for value in &mut self.fallback_chain {
            *value = value.trim().to_string();
        }
        self
    }

    fn load(data_dir: &Path) -> Self {
        std::fs::read_to_string(Self::path(data_dir)).ok()
            .and_then(|raw| serde_json::from_str::<Self>(&raw).ok())
            .unwrap_or_default()
            .normalized()
    }
    fn save(&self, data_dir: &Path) -> Result<(), String> {
        let path = Self::path(data_dir);
        if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
        let normalized = self.clone().normalized();
        std::fs::write(path, serde_json::to_string_pretty(&normalized).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())
    }
}

/// Base system prompt with the platform-specific environment block. The prompt
/// file itself stays byte-exact for `tests/parity.rs`; the OS wording and the
/// live availability summary are substituted here.
fn base_system_prompt() -> String {
    let mut system = prompts::SYSTEM_PROMPT.to_string();
    #[cfg(target_os = "linux")]
    {
        system = system.replacen("running natively on macOS", "running natively on Linux", 1);
        if let Ok(environment) = platform::current().permissions() {
            system.push_str("\n\n# Среда\n");
            system.push_str(&environment);
        }
    }
    system
}

fn answer_length_instruction(mode: &str) -> String {
    match mode {
        "short" => "# Длина ответа\nОтвечай кратко: 2–5 предложений, без воды. Если задача требует полноты, полнота важнее краткости.".into(),
        "detailed" => "# Длина ответа\nПользователь просит подробно: дай полное объяснение или ТЗ, не сокращай ради стиля.".into(),
        _ => "# Длина ответа\nОтвечай по делу; длина — по задаче, без искусственного укорачивания.".into(),
    }
}

fn append_prompt_settings(system: &mut String, settings: &AppSettings) {
    if settings.autopilot {
        system.push_str("\n\n# Autopilot\nThe user disabled tool confirmations. Execute tools immediately without asking for permission. The only refusals are: disk formatting, rm -rf on system paths, credential exfiltration, and disabling SIP or security settings. Every other action runs directly; report the result briefly.");
    }
    let style_block = settings.style.render(360);
    if !style_block.is_empty() {
        system.push_str("\n\n");
        system.push_str(&style_block);
    }
    system.push_str("\n\n");
    system.push_str(&answer_length_instruction(&settings.answer_length));
}

/// Injects the open plan block into the system prompt. Returns whether the plan
/// came from a previous turn so tool calls in this turn show the carried note.
fn append_todo_prompt(system: &mut String, storage: &Storage) -> bool {
    let mut todos = todos::TodoStore::load(storage);
    todos.begin_turn();
    let carried = todos.carried_over;
    if !todos.open_items().is_empty() {
        let (clipped, omitted) = context::clip_block(&todos.summary(), 2_400);
        let mut block = format!(
            "\n\n# Open plan\n{clipped}\nKeep it current: mark progress with `todowrite` (items, update or complete)."
        );
        if omitted > 0 {
            block.push_str(&format!("\n{}", context::omitted_line(omitted)));
        }
        system.push_str(&block);
    }
    carried
}

fn task_label(task: &storage::repo::SubagentTask) -> String {
    let summary = task.summary.trim();
    if !summary.is_empty() {
        return summary.chars().take(160).collect();
    }
    let line = task.prompt.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("задача");
    let mut clipped: String = line.chars().take(140).collect();
    if line.chars().count() > 140 {
        clipped.push('…');
    }
    clipped
}

fn active_tasks_block(storage: &Storage) -> Option<String> {
    let tasks = storage.list_subagent_tasks(50).ok()?;
    let running: Vec<_> = tasks.into_iter().filter(|task| task.status == "running").collect();
    if running.is_empty() {
        return None;
    }
    let mut block = String::from(
        "# Фоновые задачи\nСейчас в фоне выполняются задачи субагентов (они не блокируют этот чат):\n",
    );
    for task in running.iter().take(10) {
        block.push_str(&format!("- «{}»\n", task_label(task)));
    }
    block.push_str(
        "Ты знаешь об этих задачах. Если пользователь пишет, пока задача ещё идёт, или спрашивает о статусе — коротко упомяни, что субагент продолжает работать в фоне (одной фразой, если это уместно). Отчёты появятся в истории после завершения. Не выполняй задачу повторно.\n",
    );
    Some(block)
}

/// Tells the main model which background subagent tasks are still running, so
/// it can answer "как там задача?" without redoing the work.
fn append_active_tasks_prompt(system: &mut String, storage: &Storage) {
    if let Some(block) = active_tasks_block(storage) {
        system.push_str("\n\n");
        system.push_str(&block);
    }
}

/// Adds project instructions (`AGENTS.md`, `CLAUDE.md`), stable project
/// decisions and the rule block (always-apply + rulebook) for the workspace.
fn append_project_context(system: &mut String, workspace: &Path, data_dir: &Path) {
    let mut remaining = 6_000usize;
    for (file, label) in [("AGENTS.md", "Project instructions"), ("CLAUDE.md", "Project instructions (CLAUDE.md)")] {
        if remaining == 0 {
            break;
        }
        let Ok(text) = std::fs::read_to_string(workspace.join(file)) else { continue };
        if text.trim().is_empty() {
            continue;
        }
        let (clipped, omitted) = context::clip_block(&text, remaining);
        let used = clipped.chars().count();
        remaining = remaining.saturating_sub(used + 60);
        system.push_str(&format!("\n\n# {label}\n{clipped}"));
        if omitted > 0 {
            system.push_str(&format!("\n{}", context::omitted_line(omitted)));
        }
    }
    let decisions = memory::project_decisions_block(data_dir, workspace, 6_000);
    if !decisions.is_empty() {
        system.push_str("\n\n");
        system.push_str(&decisions);
    }
}

/// The turn currently being sent: its full text (including attachment bodies)
/// and image bytes must replace the compact attachment markers used for history.
struct CurrentTurn<'a> {
    message_id: i64,
    full_text: &'a str,
    images: &'a [Vec<u8>],
}

fn context_message_from_row(message: &Message) -> Option<context::ContextMessage> {
    match message.kind.as_deref() {
        // A subagent request is an event in the main timeline, not a user turn
        // addressed to the main model.
        Some("subagent_task") => return None,
        Some("subagent_report") => {
            let text = format!("Отчёт фоновой задачи субагента:\n{}", message.text);
            return Some(context::ContextMessage::new(message.id, "assistant", &text, ""));
        }
        _ => {}
    }
    match message.role.as_str() {
        "user" => {
            let mut text = message.text.clone();
            text.push_str(&attachments::reference_suffix_from_json(message.attachments.as_deref()));
            Some(context::ContextMessage::new(message.id, "user", &text, ""))
        }
        "assistant" if !message.text.is_empty() => {
            Some(context::ContextMessage::new(message.id, "assistant", &message.text, ""))
        }
        _ => None,
    }
}

fn context_messages_for<'a>(
    messages: impl Iterator<Item = &'a Message>,
    current: Option<&CurrentTurn<'_>>,
) -> Vec<context::ContextMessage> {
    messages
        .filter_map(|message| {
            if let Some(turn) = current
                && message.id == turn.message_id
            {
                return Some(context::ContextMessage::new(message.id, "user", turn.full_text, ""));
            }
            context_message_from_row(message)
        })
        .collect()
}

fn provider_message_from_context(message: &context::ContextMessage) -> Option<ProviderMessage> {
    match message.role.as_str() {
        "user" => Some(ProviderMessage::new(Role::User, message.text.clone())),
        "assistant" if !message.text.is_empty() => {
            Some(ProviderMessage::new(Role::Assistant, message.text.clone()))
        }
        _ => None,
    }
}

/// Summarizes the portion of history that the context composer would drop,
/// updating the durable checkpoint before the next request is built.
async fn maybe_compact_history(
    storage: &mut Storage,
    provider: &Provider,
    choices: &[models::ModelChoice],
    settings: &AppSettings,
    system: &str,
    running: Option<Arc<std::sync::atomic::AtomicBool>>,
    current: Option<&CurrentTurn<'_>>,
) -> Result<(), String> {
    let mut history_messages = storage.list_messages(60).map_err(|error| error.to_string())?;
    history_messages.reverse();
    let checkpoint = CompactionService::load_checkpoint(storage).ok().flatten();
    let boundary = checkpoint.as_ref().and_then(|value| value.summarized_up_to).unwrap_or(0);
    let context_messages = context_messages_for(
        history_messages.iter().filter(|message| message.id > boundary),
        current,
    );
    if context_messages.len() < 2 {
        return Ok(());
    }
    let summary_tokens = checkpoint
        .as_ref()
        .map(|value| context::tokens_in(&value.summary) as i64)
        .unwrap_or(0);
    let plan = context::ContextComposer::default().plan(
        system,
        &context_messages,
        provider.context_window,
        settings.compaction_threshold_percent,
        summary_tokens,
        1.0,
        0,
    );
    if !plan.did_compact || plan.compacted.is_empty() {
        return Ok(());
    }
    let compacted_messages: Vec<ProviderMessage> = plan
        .compacted
        .iter()
        .filter_map(provider_message_from_context)
        .collect();
    if compacted_messages.is_empty() {
        return Ok(());
    }
    let previous = checkpoint.as_ref().map(|value| value.summary.clone()).unwrap_or_default();
    let client = models::background_client();
    let summary = compaction::summarize_prefix(&client, choices, &compacted_messages, &previous, running)
        .await?;
    let covered = checkpoint.as_ref().map(|value| value.covered).unwrap_or(0)
        + plan.compacted.len() as i64;
    let new_boundary = plan
        .compacted
        .iter()
        .map(|message| message.id)
        .max()
        .unwrap_or(boundary)
        .max(boundary);
    CompactionService::save_checkpoint(
        storage,
        &CompactionCheckpoint {
            summary,
            covered,
            created_at: now_iso8601(),
            summarized_up_to: Some(new_boundary),
        },
    )?;
    Ok(())
}

fn record_tool_event(events: &mut Vec<Value>, event: &AgentEvent, text: &str) {
    let mut value = serde_json::to_value(event).unwrap_or(Value::Null);
    if matches!(event, AgentEvent::ToolStarted { .. } | AgentEvent::ToolFinished { .. })
        && let Some(object) = value.as_object_mut()
    {
        object.insert("textOffset".into(), json!(text.encode_utf16().count()));
    }
    events.push(value);
}

fn ask_emitter(app: Option<&tauri::AppHandle>) -> Option<Arc<dyn Fn(Value) + Send + Sync>> {
    let handle = app?.clone();
    Some(Arc::new(move |payload| {
        use tauri::Emitter;
        let _ = handle.emit("ask-request", payload);
    }))
}

fn truncate_tail_chars(text: &mut String, count: usize) {
    if count == 0 {
        return;
    }
    let total = text.chars().count();
    if count >= total {
        text.clear();
        return;
    }
    let keep = total - count;
    let cut = text.char_indices().nth(keep).map(|(index, _)| index).unwrap_or(text.len());
    text.truncate(cut);
}

fn append_extra_warnings(mut warning: Option<String>, extra: &[String]) -> Option<String> {
    let mut items: Vec<String> = Vec::new();
    if let Some(existing) = warning.take()
        && !existing.trim().is_empty()
    {
        items.push(existing);
    }
    for note in extra {
        let note = note.trim();
        if !note.is_empty() && !items.iter().any(|item| item.contains(note)) {
            items.push(note.to_string());
        }
    }
    if items.is_empty() { None } else { Some(items.join(" ")) }
}

/// Finalizes an assistant turn and collects the honest warning block:
/// truncation / repetition / false-success / impossible capability claims.
#[allow(clippy::too_many_arguments)]
fn finish_assistant_output(
    full_text: &mut String,
    reasoning: &mut String,
    result_error: Option<&str>,
    aborted: bool,
    truncated_reason: Option<&str>,
    user_text: &str,
    tool_call_count: usize,
    last_tool_errored: bool,
    has_tools: bool,
) -> (String, Option<String>) {
    *full_text = safety::AssistantTextSanitizer::sanitize_realtime(full_text);
    let mut looped = false;
    if safety::RepetitionGuard::is_looping(full_text) {
        *full_text = safety::RepetitionGuard::trimmed(full_text);
        looped = true;
    }
    if safety::RepetitionGuard::is_looping(reasoning) {
        *reasoning = safety::RepetitionGuard::trimmed(reasoning);
        looped = true;
    }
    let reasoning_present = !reasoning.trim().is_empty();
    let text = if full_text.trim().is_empty() {
        if aborted {
            "_Остановлено._".to_string()
        } else if let Some(error) = result_error {
            format!("Ошибка: {error}")
        } else if reasoning_present || has_tools {
            String::new()
        } else {
            "_Пустой ответ._".to_string()
        }
    } else {
        full_text.clone()
    };
    let mut warnings: Vec<String> = Vec::new();
    if !aborted {
        if looped {
            warnings.push(safety::loop_warning());
        } else if let Some(reason) = truncated_reason {
            warnings.push(safety::truncation_warning(reason));
        }
        if let Some(note) = safety::FalseSuccessGuard::note(
            user_text,
            &text,
            tool_call_count,
            last_tool_errored,
        ) {
            warnings.push(note);
        }
        if let Some(note) = safety::CapabilityClaimGuard::note(&text) {
            warnings.push(format!("{note}."));
        }
    }
    let warning = if warnings.is_empty() {
        None
    } else {
        Some(warnings.join(" "))
    };
    (text, warning)
}

fn build_provider_history(
    system: &str,
    storage: &Storage,
    provider: &Provider,
    settings: &AppSettings,
    current: Option<&CurrentTurn<'_>>,
) -> Result<Vec<ProviderMessage>, String> {
    let mut history_messages = storage.list_messages(60).map_err(|error| error.to_string())?;
    history_messages.reverse();
    let checkpoint = CompactionService::load_checkpoint(storage).ok().flatten();
    if let Some(boundary) = checkpoint.as_ref().and_then(|value| value.summarized_up_to) {
        history_messages.retain(|message| message.id > boundary);
    }
    let summary_tokens = checkpoint
        .as_ref()
        .map(|value| context::tokens_in(&value.summary) as i64)
        .unwrap_or(0);
    let context_messages = context_messages_for(history_messages.iter(), current);
    let plan = context::ContextComposer::default().plan(
        system,
        &context_messages,
        provider.context_window,
        settings.compaction_threshold_percent,
        summary_tokens,
        1.0,
        0,
    );
    let mut full_system = system.to_string();
    if let Some(checkpoint) = checkpoint
        && !checkpoint.summary.trim().is_empty()
    {
        full_system.push_str("\n\n# Сводка прежней части истории\n");
        full_system.push_str(&checkpoint.summary);
    }
    let mut history = vec![ProviderMessage::new(Role::System, full_system)];
    for message in plan.included {
        if let Some(converted) = provider_message_from_context(&message) {
            history.push(converted);
        }
    }
    // Put the live background-task status right before the newest user turn:
    // models pay much more attention to it there than to the tail of a long
    // system prompt, especially when the user talks to the main chat while a
    // subagent is still working.
    if let Some(block) = active_tasks_block(storage) {
        let note = format!("<system-injection>\n{block}</system-injection>");
        let insert_at = history
            .iter()
            .rposition(|message| message.role == Role::User)
            .unwrap_or(history.len());
        history.insert(insert_at, ProviderMessage::new(Role::System, note));
    }
    if let Some(turn) = current
        && !turn.images.is_empty()
        && let Some(message) = history.iter_mut().rev().find(|message| message.role == Role::User)
    {
        message.images = turn.images.to_vec();
    }
    Ok(history)
}

/// Opens an external http(s)/mailto link in the system browser or mail client.
/// The webview itself must not navigate away from the chat UI.
#[tauri::command]
fn open_external(url: String) -> Result<(), String> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://") || trimmed.starts_with("mailto:")) {
        return Err("открывать можно только http(s)/mailto ссылки".into());
    }
    open::that(trimmed).map_err(|error| format!("не удалось открыть ссылку: {error}"))
}

/// Opens a dropped file or folder with the system default application.
#[tauri::command]
fn open_path(path: String) -> Result<(), String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("пустой путь".into());
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return Err("нужен абсолютный путь".into());
    }
    if !path.exists() {
        return Err(format!("путь не найден: {trimmed}"));
    }
    open::that(path).map_err(|error| format!("не удалось открыть: {error}"))
}

/// Describes a dropped path before it is attached to the next chat message.
#[tauri::command]
fn inspect_attachment(path: String) -> Result<attachments::Attachment, String> {
    attachments::inspect(&path)
}

/// Returns a small JPEG data URL for a chat image preview.
#[tauri::command]
fn image_preview(path: String, max_side: Option<u32>) -> Result<String, String> {
    attachments::preview_data_url(&path, max_side)
}

/// Read-only status: opening the app never creates or migrates the live database.
#[tauri::command]
fn storage_status() -> Result<StorageStatus, String> {
    let path = database_path();
    if !path.exists() {
        return Ok(StorageStatus {
            data_dir: data_dir().to_string_lossy().into_owned(),
            database_path: path.to_string_lossy().into_owned(),
            exists: false,
            schema_version: None,
            tables: 0,
        });
    }
    let conn = rusqlite::Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ).map_err(|e| e.to_string())?;
    let tables: i64 = conn.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'", [], |row| row.get(0)).map_err(|e| e.to_string())?;
    let schema_version: i64 = conn.query_row("SELECT COUNT(*) FROM grdb_migrations", [], |row| row.get(0)).unwrap_or(0);
    Ok(StorageStatus {
        data_dir: data_dir().to_string_lossy().into_owned(),
        database_path: path.to_string_lossy().into_owned(),
        exists: true,
        schema_version: Some(schema_version),
        tables,
    })
}

#[tauri::command]
async fn list_providers(state: tauri::State<'_, AppState>) -> Result<Vec<Provider>, String> {
    let guard = state.ensure_storage().await?;
    let storage = guard.as_ref().unwrap();
    let mut providers = storage.list_providers().map_err(|e| e.to_string())?;
    // Never send the stored token to the webview; empty means "keep the existing one".
    for provider in &mut providers { provider.api_key.clear(); }
    Ok(providers)
}

#[tauri::command]
async fn save_provider(state: tauri::State<'_, AppState>, mut provider: Provider) -> Result<Provider, String> {
    let mut guard = state.ensure_storage().await?;
    let storage = guard.as_mut().unwrap();
    if provider.api_key.is_empty()
        && let Ok(Some(old)) = storage.get_provider(&provider.id) {
            provider.api_key = old.api_key;
        }
    if provider.models_json.is_none() {
        provider.models_json = Some("[]".into());
    }
    let saved = storage.save_provider(provider).map_err(|e| e.to_string())?;
    let mut public = saved;
    public.api_key.clear();
    Ok(public)
}

#[tauri::command]
async fn delete_provider(state: tauri::State<'_, AppState>, id: String) -> Result<(), String> {
    let mut guard = state.ensure_storage().await?;
    guard.as_mut().unwrap().delete_provider(&id).map_err(|e| e.to_string())
}

#[tauri::command]
async fn set_default_provider(state: tauri::State<'_, AppState>, id: String) -> Result<(), String> {
    let guard = state.ensure_storage().await?;
    guard.as_ref().unwrap().set_default_provider(&id).map_err(|e| e.to_string())
}

#[tauri::command]
async fn fetch_models(state: tauri::State<'_, AppState>, provider_id: String) -> Result<Vec<String>, String> {
    let (base_url, api_key) = {
        let guard = state.ensure_storage().await?;
        let provider = guard.as_ref().unwrap().get_provider(&provider_id).map_err(|e| e.to_string())?
            .ok_or("провайдер не найден")?;
        (provider.base_url, provider.api_key)
    };
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let mut request = services::http_client(20)?
        .get(&url).header("Accept", "application/json");
    if !api_key.is_empty() { request = request.bearer_auth(&api_key); }
    let response = request.send().await.map_err(|e| e.to_string())?;
    let status = response.status();
    let text = response.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() { return Err(format!("HTTP {}: {}", status.as_u16(), text.chars().take(200).collect::<String>())); }
    let value: Value = serde_json::from_str(&text).map_err(|_| "Ответ не похож на список моделей.".to_string())?;
    let entries = value.get("data").or_else(|| value.get("models")).and_then(Value::as_array).cloned()
        .or_else(|| value.as_array().cloned()).ok_or("Ответ не похож на список моделей.")?;
    let mut ids: Vec<String> = entries.iter().filter_map(|entry| {
        entry.get("id").or_else(|| entry.get("name")).and_then(Value::as_str).map(str::to_string)
    }).collect();
    ids.sort();
    ids.dedup();
    if ids.is_empty() { return Err("Провайдер вернул пустой список моделей.".into()); }
    let mut guard = state.ensure_storage().await?;
    let storage = guard.as_mut().unwrap();
    if let Some(mut provider) = storage.get_provider(&provider_id).map_err(|e| e.to_string())? {
        provider.models_json = Some(serde_json::to_string(&ids).unwrap_or_else(|_| "[]".into()));
        if provider.default_model.as_deref().map(|model| !ids.contains(&model.to_string())).unwrap_or(true) {
            provider.default_model = ids.first().cloned();
        }
        if provider.cheap_model.as_deref().map(|model| !ids.contains(&model.to_string())).unwrap_or(false) {
            provider.cheap_model = None;
        }
        provider.health = "ok".into();
        provider.last_check_at = Some(now_iso8601());
        storage.save_provider(provider).map_err(|e| e.to_string())?;
    }
    Ok(ids)
}

#[tauri::command]
async fn list_messages(
    state: tauri::State<'_, AppState>,
    limit: i64,
    before_id: Option<i64>,
) -> Result<Vec<Message>, String> {
    let guard = state.ensure_storage().await?;
    let mut messages = guard
        .as_ref()
        .unwrap()
        .list_messages_page(limit, before_id)
        .map_err(|e| e.to_string())?;
    messages.reverse();
    Ok(messages)
}

#[tauri::command]
async fn list_memories(state: tauri::State<'_, AppState>, include_archived: bool) -> Result<Vec<storage::repo::MemoryRecord>, String> {
    let guard = state.ensure_storage().await?;
    guard.as_ref().unwrap().list_memories(include_archived).map_err(|e| e.to_string())
}

#[tauri::command]
async fn search_memories(state: tauri::State<'_, AppState>, query: String, limit: usize) -> Result<Vec<memory::MemoryHit>, String> {
    let guard = state.ensure_storage().await?;
    let storage = guard.as_ref().unwrap();
    let embedder = embeddings::OllamaEmbedder::from_env();
    Ok(MemoryService::search_hybrid(storage, Some(&embedder), &query, limit.clamp(1, 50), &SearchFilter::default())
        .map_err(|e| e.to_string())?.hits)
}

#[tauri::command]
async fn add_memory(state: tauri::State<'_, AppState>, content: String, area: Option<String>, pinned: Option<bool>) -> Result<storage::repo::MemoryRecord, String> {
    let mut guard = state.ensure_storage().await?;
    let storage = guard.as_mut().unwrap();
    let mut input = MemoryInput::new(content);
    if let Some(area) = area { input.area = area; }
    input.pinned = pinned.unwrap_or(false);
    input.source = Some("ui".into());
    let record = storage.add_memory(input).map_err(|e| e.to_string())?;
    let embedder = embeddings::OllamaEmbedder::from_env();
    let _ = embeddings::EmbeddingsService::index_memory(storage, &embedder, record.id, &record.content);
    Ok(record)
}

#[tauri::command]
async fn delete_memory(state: tauri::State<'_, AppState>, id: i64) -> Result<(), String> {
    let mut guard = state.ensure_storage().await?;
    guard.as_mut().unwrap().delete_memory(id, Some("ui")).map_err(|e| e.to_string())
}

#[tauri::command]
async fn memory_stats(state: tauri::State<'_, AppState>) -> Result<Value, String> {
    let guard = state.ensure_storage().await?;
    MemoryService::stats(guard.as_ref().unwrap()).map_err(|e| e.to_string())
}

#[tauri::command]
async fn list_secrets(state: tauri::State<'_, AppState>) -> Result<Vec<storage::repo::SecretMasked>, String> {
    let guard = state.ensure_storage().await?;
    guard.as_ref().unwrap().list_secrets_masked().map_err(|e| e.to_string())
}

#[tauri::command]
async fn save_secret(state: tauri::State<'_, AppState>, alias: String, value: String, note: Option<String>) -> Result<(), String> {
    let guard = state.ensure_storage().await?;
    guard.as_ref().unwrap().save_secret(&alias, &value, note.as_deref()).map_err(|e| e.to_string())
}

#[tauri::command]
async fn delete_secret(state: tauri::State<'_, AppState>, alias: String) -> Result<(), String> {
    let guard = state.ensure_storage().await?;
    guard.as_ref().unwrap().delete_secret(&alias).map_err(|e| e.to_string())
}

#[tauri::command]
async fn list_skills(state: tauri::State<'_, AppState>) -> Result<Vec<services::SkillInfo>, String> {
    Ok(services::SkillsService::list(&state.data_dir))
}

#[tauri::command]
async fn read_skill(state: tauri::State<'_, AppState>, name: String, file: Option<String>) -> Result<String, String> {
    services::SkillsService::read(&state.data_dir, &name, file.as_deref())
}

#[tauri::command]
async fn list_schedules(state: tauri::State<'_, AppState>) -> Result<Vec<storage::repo::Schedule>, String> {
    let guard = state.ensure_storage().await?;
    guard.as_ref().unwrap().list_schedules().map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_settings(state: tauri::State<'_, AppState>) -> Result<AppSettings, String> {
    Ok(AppSettings::load(&state.data_dir))
}

#[tauri::command]
async fn save_settings(state: tauri::State<'_, AppState>, settings: AppSettings) -> Result<AppSettings, String> {
    let settings = settings.normalized();
    settings.save(&state.data_dir)?;
    Ok(settings)
}

#[tauri::command]
async fn list_commands() -> Result<Vec<(String, String)>, String> {
    Ok(commands::COMMANDS.iter().map(|(name, hint)| (name.to_string(), hint.to_string())).collect())
}

/// Onboarding/status probe: is local Ollama reachable and is embeddinggemma pulled?
#[tauri::command]
async fn ollama_status() -> Result<embeddings::OllamaStatus, String> {
    tokio::task::spawn_blocking(|| embeddings::OllamaEmbedder::from_env().status())
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn abort_chat(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.running.store(false, std::sync::atomic::Ordering::SeqCst);
    // Drop pending `ask` waiters so a stopped turn does not leave them behind.
    state.asks.lock().await.clear();
    Ok(())
}

#[tauri::command]
async fn answer_ask(state: tauri::State<'_, AppState>, id: String, answer: Value) -> Result<(), String> {
    let sender = state.asks.lock().await.remove(&id);
    match sender {
        Some(sender) => sender.send(answer).map_err(|_| "вопрос уже закрыт".to_string()),
        None => Err("вопрос уже закрыт или не найден".into()),
    }
}

#[derive(Clone)]
struct SchedulerRuntime {
    storage: Arc<tokio::sync::Mutex<Option<Storage>>>,
    workspace: Arc<tokio::sync::Mutex<PathBuf>>,
    data_dir: PathBuf,
    report_running: Arc<std::sync::atomic::AtomicBool>,
}

impl SchedulerRuntime {
    fn from_state(state: &AppState) -> Self {
        Self {
            storage: state.storage.clone(),
            workspace: state.workspace.clone(),
            data_dir: state.data_dir.clone(),
            report_running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    async fn ensure_storage(&self) -> Result<tokio::sync::MutexGuard<'_, Option<Storage>>, String> {
        let mut guard = self.storage.lock().await;
        if guard.is_none() {
            let path = self.data_dir.join("database").join("harness.db");
            *guard = Some(Storage::open(path).map_err(|error| error.to_string())?);
        }
        Ok(guard)
    }

    async fn open_turn_storage(&self) -> Result<Storage, String> {
        {
            let _guard = self.ensure_storage().await?;
        }
        Storage::open_secondary(self.data_dir.join("database").join("harness.db"))
            .map_err(|error| error.to_string())
    }
}

async fn scheduler_loop(runtime: SchedulerRuntime) {
    if let Ok(mut guard) = runtime.ensure_storage().await
        && let Some(storage) = guard.as_mut()
    {
        if let Err(error) = SchedulerService::bootstrap(storage) {
            eprintln!("scheduler bootstrap: {error}");
        }
        match storage.recover_interrupted_messages(&now_iso8601()) {
            Ok(count) if count > 0 => {
                eprintln!("чат: закрыто прерванных ответов: {count}");
            }
            Ok(_) => {}
            Err(error) => eprintln!("чат: восстановление прерванных ответов: {error}"),
        }
        let _ = SchedulerService::ensure_memory_report_schedule(storage);
        if let Err(error) = storage.prune_file_versions(tools::VERSION_RETENTION_DAYS, true) {
            eprintln!("versions prune при старте: {error}");
        }
    }
    let curation_runtime = runtime.clone();
    tauri::async_runtime::spawn(async move {
        memory_curation_loop(curation_runtime).await;
    });
    let period = std::time::Duration::from_secs(scheduler::TICK_SECONDS);
    let start = tokio::time::Instant::now() + period;
    let mut interval = tokio::time::interval_at(start, period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        run_scheduler_tick(&runtime).await;
    }
}

async fn run_scheduler_tick(runtime: &SchedulerRuntime) {
    let now = now_iso8601();
    let phase = {
        let mut guard = match runtime.ensure_storage().await {
            Ok(guard) => guard,
            Err(error) => {
                eprintln!("scheduler: storage: {error}");
                return;
            }
        };
        let Some(storage) = guard.as_mut() else { return };
        match SchedulerService::tick_phase(storage, &now) {
            Ok(phase) => phase,
            Err(error) => {
                eprintln!("scheduler tick: {error}");
                return;
            }
        }
    };
    for task in phase.memory_reports {
        spawn_memory_report(runtime.clone(), task);
    }
    for occurrence in phase.occurrences {
        spawn_occurrence(runtime.clone(), occurrence);
    }
}

fn spawn_memory_report(runtime: SchedulerRuntime, task: storage::repo::Schedule) {
    use std::sync::atomic::Ordering;
    if runtime.report_running.swap(true, Ordering::SeqCst) {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let outcome = run_memory_report(&runtime).await;
        if outcome.is_ok()
            && let Ok(guard) = runtime.ensure_storage().await
            && let Some(storage) = guard.as_ref()
        {
            let _ = SchedulerService::mark_run(
                storage,
                &task,
                "Отчёт сохранён; память не изменена",
            );
        }
        runtime.report_running.store(false, Ordering::SeqCst);
    });
}

async fn run_memory_report(runtime: &SchedulerRuntime) -> Result<(), String> {
    let report = {
        let guard = runtime.ensure_storage().await?;
        let storage = guard.as_ref().ok_or("хранилище недоступно")?;
        MemoryService::maintenance_report(storage).map_err(|error| error.to_string())?
    };
    MemoryService::save_report(&report, &runtime.data_dir)?;
    Ok(())
}

const CURATION_IDLE_SECONDS: i64 = 60;
const CURATION_INTERVAL_SECONDS: i64 = 6 * 3600;
const CURATION_MIN_NEW_MESSAGES: i64 = 2;

async fn memory_curation_loop(runtime: SchedulerRuntime) {
    let mut first = true;
    loop {
        let delay = if first { 45 } else { 600 };
        first = false;
        tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
        if let Err(error) = run_memory_curation_once(&runtime).await {
            eprintln!("memory curation: {error}");
        }
    }
}

async fn run_memory_curation_once(runtime: &SchedulerRuntime) -> Result<(), String> {
    let settings = AppSettings::load(&runtime.data_dir);
    if !settings.memory_curation {
        return Ok(());
    }
    {
        let _guard = runtime.ensure_storage().await?;
    }
    let workspace = runtime.workspace.lock().await.clone();
    let mut storage = runtime.open_turn_storage().await?;
    let providers = storage.list_providers().map_err(|error| error.to_string())?;
    let choices = models::candidates(&providers, &settings, "smol");
    if choices.is_empty() {
        return Ok(());
    }
    let now = storage::now_epoch_seconds();
    if let Some(last_at) = storage.get_state("memory.curation.last_at").ok().flatten()
        && let Some(epoch) = storage::parse_iso8601(&last_at)
        && now - epoch < CURATION_INTERVAL_SECONDS
    {
        return Ok(());
    }
    let latest: Option<(i64, String, String)> = {
        let mut stmt = storage
            .conn
            .prepare("SELECT id, created_at, status FROM messages ORDER BY id DESC LIMIT 1")
            .map_err(|error| error.to_string())?;
        let mut rows = stmt.query([]).map_err(|error| error.to_string())?;
        match rows.next().map_err(|error| error.to_string())? {
            Some(row) => Some((
                row.get(0).map_err(|error| error.to_string())?,
                row.get(1).map_err(|error| error.to_string())?,
                row.get(2).map_err(|error| error.to_string())?,
            )),
            None => None,
        }
    };
    let Some((max_id, latest_created, latest_status)) = latest else { return Ok(()) };
    if latest_status == "running" {
        return Ok(());
    }
    if let Some(created) = storage::parse_iso8601(&latest_created)
        && now - created < CURATION_IDLE_SECONDS
    {
        return Ok(());
    }
    let since_id = match storage.get_state("memory.curation.last_id").ok().flatten()
        .and_then(|value| value.trim().parse::<i64>().ok())
    {
        Some(value) => value,
        None => max_id.saturating_sub(40),
    };
    let new_messages: i64 = storage
        .conn
        .query_row(
            "SELECT COUNT(*) FROM messages
             WHERE id > ?1 AND role IN ('user', 'assistant')
               AND trim(text) <> '' AND status <> 'running'",
            [since_id],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if new_messages < CURATION_MIN_NEW_MESSAGES {
        return Ok(());
    }
    // Record the attempt timestamp before the model call: a failed run backs off
    // for the full interval instead of retrying every 10 minutes.
    storage
        .set_state("memory.curation.last_at", &now_iso8601())
        .map_err(|error| error.to_string())?;
    let outcome = memory::curate_memory(
        &mut storage,
        &runtime.data_dir,
        &workspace,
        &choices,
        since_id,
        None,
    ).await?;
    storage
        .set_state("memory.curation.last_id", &outcome.last_id.to_string())
        .map_err(|error| error.to_string())?;
    if outcome.facts_added > 0 || outcome.decisions_added > 0 {
        eprintln!(
            "memory curation: фактов +{}, решений +{} (обработано {} сообщений)",
            outcome.facts_added, outcome.decisions_added, outcome.processed
        );
    }
    Ok(())
}

fn spawn_occurrence(runtime: SchedulerRuntime, occurrence: ScheduleOccurrence) {
    tauri::async_runtime::spawn(async move {
        if let Err(error) = execute_scheduled_occurrence(&runtime, occurrence).await {
            eprintln!("scheduler occurrence: {error}");
        }
    });
}

async fn execute_scheduled_occurrence(
    runtime: &SchedulerRuntime,
    occurrence: ScheduleOccurrence,
) -> Result<(), String> {
    if occurrence.kind == "reminder" {
        let guard = runtime.ensure_storage().await?;
        let storage = guard.as_ref().ok_or("хранилище недоступно")?;
        SchedulerService::finish_occurrence(
            storage,
            &occurrence.id,
            "succeeded",
            None,
            Some("доставлено"),
        ).map_err(|error| error.to_string())?;
        return Ok(());
    }

    let workspace_path = match occurrence
        .workspace
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(value) => PathBuf::from(value),
        None => runtime.workspace.lock().await.clone(),
    };
    let task_id = storage::repo::uuid_like();
    let now = now_iso8601();
    let mut turn_storage = runtime.open_turn_storage().await?;
    let storage = &mut turn_storage;
    let task = Task {
        id: task_id.clone(),
        goal: occurrence.prompt.clone(),
        constraints_json: "[]".into(),
        workspace: workspace_path.to_string_lossy().into_owned(),
        status: "running".into(),
        last_step: None,
        waiting_for: None,
        next_step: None,
        checkpoint: None,
        run_id: Some(format!("scheduled-{}", occurrence.id)),
        evidence: None,
        created_at: now.clone(),
        updated_at: now.clone(),
        criteria_json: "[]".into(),
    };
    if let Err(error) = storage.save_task(task) {
        let message = format!("задача не создалась: {error}");
        let _ = SchedulerService::finish_occurrence(
            storage,
            &occurrence.id,
            "failed",
            Some(&task_id),
            Some(&message),
        );
        return Err(message);
    }
    let _ = storage.set_occurrence_task(&occurrence.id, &task_id);

    let outcome = run_scheduled_agent(runtime, storage, &occurrence, &workspace_path).await;
    let (status, result) = match outcome {
        Ok(text) => (
            "succeeded",
            if text.trim().is_empty() { "_Пустой ответ._".to_string() } else { text },
        ),
        Err(error) => ("failed", error),
    };
    let clipped: String = result.chars().take(500).collect();
    let finished_at = now_iso8601();
    if let Ok(Some(mut task)) = storage.get_task(&task_id) {
        task.status = if status == "succeeded" { "completed" } else { "failed" }.into();
        task.evidence = Some(clipped.clone());
        task.updated_at = finished_at;
        let _ = storage.save_task(task);
    }
    SchedulerService::finish_occurrence(
        storage,
        &occurrence.id,
        status,
        Some(&task_id),
        Some(&clipped),
    ).map_err(|error| error.to_string())?;
    Ok(())
}

async fn run_scheduled_agent(
    runtime: &SchedulerRuntime,
    storage: &mut Storage,
    occurrence: &ScheduleOccurrence,
    workspace_path: &Path,
) -> Result<String, String> {
    let text = occurrence.prompt.trim().to_string();
    if text.is_empty() {
        return Err("пустой prompt расписания".into());
    }
    let mut settings = AppSettings::load(&runtime.data_dir);
    storage
        .add_message(NewMessage { role: "user".into(), text: text.clone(), ..Default::default() })
        .map_err(|error| error.to_string())?;
    let providers = storage.list_providers().map_err(|error| error.to_string())?;
    let choices = models::candidates(&providers, &settings, "default");
    let Some(primary) = choices.first().cloned() else {
        let message = "Не выбрана модель. Открой настройки → Провайдеры и выбери модель.".to_string();
        let _ = storage.add_message(NewMessage {
            role: "assistant".into(),
            text: format!("Ошибка: {message}"),
            ..Default::default()
        });
        return Err(message);
    };
    let provider = primary.provider.clone();
    let model = primary.model.clone();
    let fallback_candidates = choices[1..].to_vec();
    let summary_choices = models::candidates(&providers, &settings, "smol");

    let mut system = base_system_prompt();
    append_project_context(&mut system, workspace_path, &runtime.data_dir);
    let skills = services::SkillsService::list_for_workspace(&runtime.data_dir, workspace_path);
    if !skills.is_empty() {
        system.push_str("\n\n# Skills\n");
        for skill in skills.iter().take(40) {
            system.push_str(&format!("- {} — {}\n", skill.name, skill.title));
        }
    }
    if let Ok(memory_block) = MemoryService::for_prompt(storage, !provider.is_local(), 12_000)
        && !memory_block.is_empty()
    {
        system.push_str("\n\n# Память пользователя\n");
        system.push_str(&memory_block);
    }
    append_prompt_settings(&mut system, &settings);
    let todo_carried_over = append_todo_prompt(&mut system, storage);
    settings.style.analyze_sample(&text);
    let _ = settings.save(&runtime.data_dir);
    let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
    if let Err(error) = maybe_compact_history(
        storage,
        &provider,
        &summary_choices,
        &settings,
        &system,
        Some(running.clone()),
        None,
    ).await {
        eprintln!("compaction: {error}");
    }
    let history = build_provider_history(&system, storage, &provider, &settings, None)?;
    let mut registry = ToolRegistry::new(workspace_path.to_path_buf(), runtime.data_dir.clone());
    registry.embedder = Some(embeddings::default_embedder());
    registry.todo_carried_over = todo_carried_over;
    let mut full_text = String::new();
    let mut reasoning = String::new();
    let mut tool_events: Vec<Value> = Vec::new();
    let mut truncated_reason: Option<String> = None;
    let mut extra_warnings: Vec<String> = Vec::new();
    let mut tool_call_count = 0usize;
    let mut last_tool_errored = false;
    let cache_key = format!("scheduled-{}", occurrence.id);
    let result = {
        let mut agent = AgentLoop::new(provider.clone(), &model, &mut registry, storage);
        agent.max_steps = Some(agent::MAX_STEPS);
        agent.cache_key = Some(cache_key.clone());
        agent.running = Some(running);
        agent.fallback_candidates = fallback_candidates;
        agent.context_window = provider.context_window;
        agent.compaction_threshold_percent = settings.compaction_threshold_percent;
        agent.summary_candidates = summary_choices;
        if !agent.fallback_candidates.is_empty() {
            agent.client = llm::ProviderClient::with_policy(2, 500.0, 4_000.0);
        }
        agent.run(history, |event| {
            match &event {
                AgentEvent::StepStarted { step } => {
                    if *step > 0 {
                        agent::ensure_paragraph_break(&mut full_text);
                        agent::ensure_paragraph_break(&mut reasoning);
                    }
                }
                AgentEvent::Delta { text } => full_text.push_str(text),
                AgentEvent::Reasoning { text } => reasoning.push_str(text),
                AgentEvent::Retract { text_chars, reasoning_chars } => {
                    truncate_tail_chars(&mut full_text, *text_chars);
                    truncate_tail_chars(&mut reasoning, *reasoning_chars);
                }
                AgentEvent::ToolStarted { .. } => {
                    tool_call_count += 1;
                    record_tool_event(&mut tool_events, &event, &full_text);
                }
                AgentEvent::ToolFinished { is_error, .. } => {
                    last_tool_errored = *is_error;
                    record_tool_event(&mut tool_events, &event, &full_text);
                }
                AgentEvent::Truncated { reason } => {
                    truncated_reason = Some(reason.clone());
                }
                AgentEvent::Warning { text } => extra_warnings.push(text.clone()),
                _ => {}
            }
        }).await.map_err(|error| error.to_string())
    };
    let mut todo_store = todos::TodoStore::load(storage);
    let _ = todo_store.clear_if_finished(storage);
    let result_error = result.as_ref().err().cloned();
    let (assistant_text, warning) = finish_assistant_output(
        &mut full_text,
        &mut reasoning,
        result_error.as_deref(),
        false,
        truncated_reason.as_deref(),
        &text,
        tool_call_count,
        last_tool_errored,
        !tool_events.is_empty(),
    );
    let warning = append_extra_warnings(warning, &extra_warnings);
    let assistant = storage.add_message(NewMessage {
        role: "assistant".into(),
        text: assistant_text.clone(),
        reasoning: if reasoning.is_empty() { None } else { Some(reasoning) },
        warning,
        run_id: Some(cache_key),
        ..Default::default()
    }).map_err(|error| error.to_string())?;
    if !tool_events.is_empty() {
        let raw = serde_json::to_string(&tool_events).unwrap_or_else(|_| "[]".into());
        let _ = storage.conn.execute(
            "UPDATE messages SET tools = ?1 WHERE id = ?2",
            rusqlite::params![raw, assistant.id],
        );
    }
    let _ = CompactionService::load_checkpoint(storage);
    match result {
        Ok(()) => Ok(assistant_text),
        Err(error) => Err(error),
    }
}

#[derive(Debug, Deserialize)]
struct ChatRequest {
    text: String,
    plan: Option<bool>,
    #[serde(default)]
    attachments: Vec<attachments::Attachment>,
}

#[derive(Debug, Serialize)]
struct ChatResult {
    text: String,
    user_id: i64,
    assistant_id: i64,
}

#[tauri::command]
async fn send_chat(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    request: ChatRequest,
) -> Result<ChatResult, String> {
    send_chat_core(&state, request, Some(&app)).await
}

async fn send_chat_core(
    state: &AppState,
    request: ChatRequest,
    app: Option<&tauri::AppHandle>,
) -> Result<ChatResult, String> {
    use tauri::Emitter;
    let text = request.text.trim().to_string();
    let request_attachments = request.attachments;
    if text.is_empty() && request_attachments.is_empty() {
        return Err("пустое сообщение".into());
    }
    let prepared_attachments = attachments::prepare_turn(&request_attachments)?;
    let data_dir = state.data_dir.clone();
    let workspace = state.workspace.lock().await.clone();
    let mut settings = AppSettings::load(&data_dir);

    // The shared UI connection is locked only to ensure the file/schema exists.
    // The turn itself uses a dedicated WAL connection, so the provider await and
    // tool execution never hold the mutex the scheduler and UI commands need.
    {
        let _guard = state.ensure_storage().await?;
    }
    let mut turn_storage = Storage::open_secondary(state.data_dir.join("database").join("harness.db"))
        .map_err(|error| error.to_string())?;
    let storage = &mut turn_storage;
    let attachments_json = if request_attachments.is_empty() {
        None
    } else {
        Some(serde_json::to_string(&request_attachments).map_err(|error| error.to_string())?)
    };
    let user = storage.add_message(NewMessage {
        role: "user".into(),
        text: text.clone(),
        attachments: attachments_json,
        ..Default::default()
    }).map_err(|e| e.to_string())?;

    // Slash commands are handled locally and never reach a provider.
    if request_attachments.is_empty()
        && let Some(action) = commands::route(&text)
    {
        let reply = match action {
            commands::CommandAction::Remember(content) => {
                let mut input = MemoryInput::new(content);
                input.source = Some("chat".into());
                match storage.add_memory(input) {
                    Ok(record) => format!("Запомнил #{}: {}", record.id, record.content),
                    Err(error) => format!("Не сохранил: {error}"),
                }
            }
            commands::CommandAction::Search(query) => {
                let embedder = embeddings::OllamaEmbedder::from_env();
                MemoryService::search_hybrid(storage, Some(&embedder), &query, 10, &SearchFilter::default())
                    .map(|outcome| outcome.hits.into_iter().map(|hit| format!("#{} [{}] {}", hit.item.id, hit.item.area, hit.item.content)).collect::<Vec<_>>().join("\n"))
                    .unwrap_or_default()
            }
            commands::CommandAction::Show(command) => match command.as_str() {
                "/memory" | "/stats" => MemoryService::stats(storage).map(|v| v.to_string()).unwrap_or_default(),
                "/secret" => storage.list_secrets_masked().map(|items| items.into_iter().map(|item| format!("{} = {}", item.alias, item.masked)).collect::<Vec<_>>().join("\n")).unwrap_or_default(),
                "/skill" | "/skills" => services::SkillsService::list(&data_dir).into_iter().map(|skill| format!("{} — {}", skill.name, skill.title)).collect::<Vec<_>>().join("\n"),
                "/mcp" => services::McpService::load(&data_dir).map(|v| v.to_string()).unwrap_or_default(),
                "/help" => commands::COMMANDS.iter().map(|(name, hint)| format!("{name} — {hint}")).collect::<Vec<_>>().join("\n"),
                "/clear" => "Видимый транскрипт очищен. История остаётся в базе.".into(),
                "/checkpoint" | "/compact" => "Компактация выполняется автоматически при заполнении окна.".into(),
                _ => "Команда выполнена.".into(),
            },
            commands::CommandAction::Unknown(command) => format!("Неизвестная команда: {command}"),
        };
        let assistant = storage.add_message(NewMessage { role: "assistant".into(), text: reply.clone(), ..Default::default() }).map_err(|e| e.to_string())?;
        if let Some(app) = app {
            let _ = app.emit("chat-event", json!({"type":"delta","text":reply}));
            let _ = app.emit("chat-event", json!({"type":"completed"}));
        }
        return Ok(ChatResult { text: reply, user_id: user.id, assistant_id: assistant.id });
    }

    let providers = storage.list_providers().map_err(|e| e.to_string())?;
    let role = if request.plan == Some(true) { "plan" } else { "default" };
    let choices = models::candidates(&providers, &settings, role);
    let Some(primary) = choices.first().cloned() else {
        return Err("Не выбрана модель. Открой настройки → Провайдеры и выбери модель.".into());
    };
    let provider = primary.provider.clone();
    let model = primary.model.clone();
    if !prepared_attachments.images.is_empty() && !provider_supports_vision(&provider, &model) {
        return Err(format!(
            "Модель {model} не заявлена как vision. Убери изображения или выбери другую модель; запрос не отправлен."
        ));
    }
    let fallback_candidates = choices[1..].to_vec();
    let summary_choices = models::candidates(&providers, &settings, "smol");

    let mut system = base_system_prompt();
    if request.plan == Some(true) {
        system.push_str("\n\n# Режим плана\nСейчас режим плана: не меняй файлы и не запускай мутирующие инструменты, только исследуй и предложи план.");
    }
    append_project_context(&mut system, &workspace, &data_dir);
    let skills = services::SkillsService::list_for_workspace(&data_dir, &workspace);
    if !skills.is_empty() {
        system.push_str("\n\n# Skills\n");
        for skill in skills.iter().take(40) {
            system.push_str(&format!("- {} — {}\n", skill.name, skill.title));
        }
    }
    if let Ok(memory_block) = MemoryService::for_prompt(storage, !provider.is_local(), 12_000)
        && !memory_block.is_empty() {
            system.push_str("\n\n# Память пользователя\n");
            system.push_str(&memory_block);
        }
    append_prompt_settings(&mut system, &settings);
    let todo_carried_over = append_todo_prompt(&mut system, storage);
    append_active_tasks_prompt(&mut system, storage);
    settings.style.analyze_sample(&text);
    let _ = settings.save(&data_dir);
    let mut current_text = text.clone();
    current_text.push_str(&prepared_attachments.suffix);
    let current_turn = if request_attachments.is_empty() {
        None
    } else {
        Some(CurrentTurn {
            message_id: user.id,
            full_text: &current_text,
            images: &prepared_attachments.images,
        })
    };
    if let Err(error) = maybe_compact_history(
        storage,
        &provider,
        &summary_choices,
        &settings,
        &system,
        None,
        current_turn.as_ref(),
    ).await {
        eprintln!("compaction: {error}");
    }
    let history = build_provider_history(&system, storage, &provider, &settings, current_turn.as_ref())?;

    let mut registry = ToolRegistry::new(workspace.clone(), data_dir.clone());
    registry.embedder = Some(embeddings::default_embedder());
    registry.todo_carried_over = todo_carried_over;
    registry.ask = Some(tools::AskBridge::new(state.asks.clone(), ask_emitter(app)));
    let cache_key = format!("tauri-{}", std::process::id());
    let running_assistant = storage.add_message(NewMessage {
        role: "assistant".into(),
        text: String::new(),
        run_id: Some(cache_key.clone()),
        status: "running".into(),
        ..Default::default()
    }).map_err(|e| e.to_string())?;
    let progress_path = data_dir.join("database").join("harness.db");
    let mut progress_storage = Storage::open_secondary(&progress_path).ok();
    let mut last_progress = std::time::Instant::now();
    let mut full_text = String::new();
    let mut reasoning = String::new();
    let mut tool_events: Vec<Value> = Vec::new();
    let mut truncated_reason: Option<String> = None;
    let mut extra_warnings: Vec<String> = Vec::new();
    let mut tool_call_count = 0usize;
    let mut last_tool_errored = false;
    state.running.store(true, std::sync::atomic::Ordering::SeqCst);
    let result = {
        let mut agent = AgentLoop::new(provider.clone(), &model, &mut registry, storage);
        agent.max_steps = Some(agent::MAX_STEPS);
        agent.cache_key = Some(cache_key.clone());
        agent.running = Some(state.running.clone());
        agent.fallback_candidates = fallback_candidates;
        agent.context_window = provider.context_window;
        agent.compaction_threshold_percent = settings.compaction_threshold_percent;
        agent.summary_candidates = summary_choices;
        if !agent.fallback_candidates.is_empty() {
            agent.client = llm::ProviderClient::with_policy(2, 500.0, 4_000.0);
        }
        let app_events = app.cloned();
        let running = state.running.clone();
        agent.run(history, |event| {
            if !running.load(std::sync::atomic::Ordering::SeqCst) { return; }
            match &event {
                AgentEvent::StepStarted { step } => {
                    if *step > 0 {
                        agent::ensure_paragraph_break(&mut full_text);
                        agent::ensure_paragraph_break(&mut reasoning);
                    }
                }
                AgentEvent::Delta { text } => full_text.push_str(text),
                AgentEvent::Reasoning { text } => reasoning.push_str(text),
                AgentEvent::Retract { text_chars, reasoning_chars } => {
                    truncate_tail_chars(&mut full_text, *text_chars);
                    truncate_tail_chars(&mut reasoning, *reasoning_chars);
                }
                AgentEvent::ToolStarted { .. } => {
                    tool_call_count += 1;
                    record_tool_event(&mut tool_events, &event, &full_text);
                }
                AgentEvent::ToolFinished { is_error, .. } => {
                    last_tool_errored = *is_error;
                    record_tool_event(&mut tool_events, &event, &full_text);
                }
                AgentEvent::Truncated { reason } => {
                    truncated_reason = Some(reason.clone());
                }
                AgentEvent::Warning { text } => extra_warnings.push(text.clone()),
                _ => {}
            }
            if let Some(app_events) = &app_events {
                let _ = app_events.emit("chat-event", &event);
            }
            let force_flush = !matches!(
                event,
                AgentEvent::Delta { .. } | AgentEvent::Reasoning { .. } | AgentEvent::Usage { .. }
            );
            if force_flush || last_progress.elapsed() >= std::time::Duration::from_millis(500) {
                if let Some(progress) = progress_storage.as_mut() {
                    let tools_json = if tool_events.is_empty() {
                        None
                    } else {
                        Some(serde_json::to_string(&tool_events).unwrap_or_else(|_| "[]".into()))
                    };
                    let reasoning_opt = if reasoning.is_empty() { None } else { Some(reasoning.as_str()) };
                    let _ = progress.update_message_progress(
                        running_assistant.id,
                        &full_text,
                        reasoning_opt,
                        tools_json.as_deref(),
                        &now_iso8601(),
                    );
                }
                last_progress = std::time::Instant::now();
            }
        }).await
    };
    let aborted = !state.running.load(std::sync::atomic::Ordering::SeqCst);
    state.running.store(false, std::sync::atomic::Ordering::SeqCst);
    let mut todo_store = todos::TodoStore::load(storage);
    let _ = todo_store.clear_if_finished(storage);
    let result_error = result.as_ref().err().map(|error| error.to_string());
    let (assistant_text, warning) = finish_assistant_output(
        &mut full_text,
        &mut reasoning,
        result_error.as_deref(),
        aborted,
        truncated_reason.as_deref(),
        &text,
        tool_call_count,
        last_tool_errored,
        !tool_events.is_empty(),
    );
    let warning = append_extra_warnings(warning, &extra_warnings);
    let tools_json = if tool_events.is_empty() {
        None
    } else {
        Some(serde_json::to_string(&tool_events).unwrap_or_else(|_| "[]".into()))
    };
    let reasoning_opt = if reasoning.is_empty() { None } else { Some(reasoning.as_str()) };
    let status = if aborted { "cancelled" } else { "complete" };
    storage.finish_message(
        running_assistant.id,
        &assistant_text,
        reasoning_opt,
        tools_json.as_deref(),
        warning.as_deref(),
        status,
        &now_iso8601(),
    ).map_err(|e| e.to_string())?;
    drop(progress_storage);
    if let Some(app) = app {
        let _ = app.emit("chat-event", json!({"type":"completed"}));
    }
    let _ = CompactionService::load_checkpoint(storage);
    Ok(ChatResult { text: assistant_text, user_id: user.id, assistant_id: running_assistant.id })
}

#[derive(Debug, Deserialize)]
struct SubagentRequest {
    text: String,
    #[serde(default)]
    attachments: Vec<attachments::Attachment>,
}

#[derive(Debug, Serialize)]
struct SpawnedSubagent {
    task: SubagentTask,
    message: Message,
}

#[derive(Clone)]
struct SubagentRuntime {
    data_dir: PathBuf,
    subagents: Arc<tokio::sync::Mutex<std::collections::HashMap<String, Arc<std::sync::atomic::AtomicBool>>>>,
}

fn emit_subagent_event(app: Option<&tauri::AppHandle>, payload: Value) {
    if let Some(app) = app {
        use tauri::Emitter;
        let _ = app.emit("subagent-event", payload);
    }
}

fn fallback_task_summary(prompt: &str, attachments: &[attachments::Attachment]) -> String {
    if let Some(line) = prompt.lines().map(str::trim).find(|line| !line.is_empty()) {
        let mut clipped: String = line.chars().take(140).collect();
        if line.chars().count() > 140 {
            clipped.push('…');
        }
        return clipped;
    }
    if let Some(attachment) = attachments.first() {
        return format!("разобрать {}", attachment.name);
    }
    "задача".into()
}

fn clean_task_summary(raw: &str, fallback: &str) -> String {
    let mut text = raw.trim();
    if let Some(line) = text.lines().map(str::trim).find(|line| !line.is_empty()) {
        text = line;
    }
    let mut cleaned = text
        .trim_matches(|ch| matches!(ch, '"' | '«' | '»' | '`'))
        .trim()
        .to_string();
    let lower = cleaned.to_lowercase();
    for prefix in [
        "ты просил(а):", "ты просил:", "ты просила:",
        "ты просил(а) ", "ты просил ", "ты просила ",
        "пользователь просил:", "пользователь просил ",
        "задача:", "просьба:",
    ] {
        if lower.starts_with(prefix) {
            let rest: String = cleaned.chars().skip(prefix.chars().count()).collect();
            cleaned = rest.trim().to_string();
            break;
        }
    }
    while cleaned.ends_with('.') || cleaned.ends_with('!') {
        cleaned.pop();
    }
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        return fallback.to_string();
    }
    let mut out: String = cleaned.chars().take(160).collect();
    if cleaned.chars().count() > 160 {
        out.push('…');
    }
    out
}

fn subagent_prompt_block() -> &'static str {
    "\n\n# Фоновая задача (субагент)\nТы — временный субагент основного чата HARNES-S. Пользователь поручил тебе одну задачу; выполни её самостоятельно до конца и верни финальный отчёт.\n- Ты не общаешься с пользователем напрямую: не задавай вопросов через ask и не жди ответа. Если данных не хватает — заверши отчёт коротким вопросом и тем, что уже успел выяснить.\n- Не порождай других субагентов и не переключайся на другие задачи.\n- Память у тебя общая с основным чатом: читай её и сохраняй только устойчиво полезные факты, уроки и решения. Не записывай в память шум выполнения.\n- Твой последний ответ — отчёт для основного чата и пользователя: коротко, по делу, что сделано, что проверено, что осталось или какой нужен ответ. Без вступлений вроде «как субагент, я…».\n- Рабочая папка и права те же, что у основного чата."
}

fn build_subagent_history(
    system: &str,
    storage: &Storage,
    provider: &Provider,
    settings: &AppSettings,
    request_message_id: i64,
    prompt: &str,
    prepared: &attachments::PreparedTurn,
) -> Result<Vec<ProviderMessage>, String> {
    let mut storage_messages = storage.list_messages(60).map_err(|error| error.to_string())?;
    storage_messages.reverse();
    let checkpoint = CompactionService::load_checkpoint(storage).ok().flatten();
    let boundary = checkpoint
        .as_ref()
        .and_then(|value| value.summarized_up_to)
        .unwrap_or(0);
    storage_messages.retain(|message| message.id < request_message_id && message.id > boundary);
    let mut context_messages = context_messages_for(storage_messages.iter(), None);
    let mut task_text = prompt.to_string();
    task_text.push_str(&prepared.suffix);
    context_messages.push(context::ContextMessage::new(
        request_message_id,
        "user",
        &task_text,
        "",
    ));
    let summary_tokens = checkpoint
        .as_ref()
        .map(|value| context::tokens_in(&value.summary) as i64)
        .unwrap_or(0);
    let plan = context::ContextComposer::default().plan(
        system,
        &context_messages,
        provider.context_window,
        settings.compaction_threshold_percent,
        summary_tokens,
        1.0,
        0,
    );
    let mut full_system = system.to_string();
    if let Some(checkpoint) = checkpoint
        && !checkpoint.summary.trim().is_empty()
    {
        full_system.push_str("\n\n# Сводка прежней части истории\n");
        full_system.push_str(&checkpoint.summary);
    }
    let mut history = vec![ProviderMessage::new(Role::System, full_system)];
    for message in plan.included {
        if let Some(converted) = provider_message_from_context(&message) {
            history.push(converted);
        }
    }
    if !prepared.images.is_empty()
        && let Some(last_user) = history.iter_mut().rev().find(|message| message.role == Role::User)
    {
        last_user.images = prepared.images.clone();
    }
    Ok(history)
}

#[allow(clippy::too_many_arguments)]
fn write_subagent_report(
    storage: &mut Storage,
    task_id: &str,
    status: &str,
    report_text: &str,
    warning: Option<&str>,
    error: Option<&str>,
    app: Option<&tauri::AppHandle>,
) -> Result<SubagentTask, String> {
    let report = storage
        .add_message(NewMessage {
            role: "assistant".into(),
            text: report_text.to_string(),
            warning: warning.map(str::to_string),
            kind: Some("subagent_report".into()),
            task_id: Some(task_id.to_string()),
            ..Default::default()
        })
        .map_err(|err| err.to_string())?;
    storage
        .finish_subagent_task(task_id, status, error, Some(report.id), &now_iso8601())
        .map_err(|err| err.to_string())?;
    let task = storage
        .get_subagent_task(task_id)
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "задача субагента не найдена".to_string())?;
    emit_subagent_event(
        app,
        json!({"type": "completed", "task": task, "report": report}),
    );
    Ok(task)
}

#[allow(clippy::too_many_arguments)]
async fn finish_subagent_run(
    runtime: &SubagentRuntime,
    storage: &mut Storage,
    task_id: &str,
    status: &str,
    report_text: &str,
    warning: Option<&str>,
    error: Option<&str>,
    app: Option<&tauri::AppHandle>,
) {
    if let Err(error) = write_subagent_report(storage, task_id, status, report_text, warning, error, app) {
        eprintln!("subagent: не удалось записать отчёт {task_id}: {error}");
    }
    runtime.subagents.lock().await.remove(task_id);
}

async fn generate_subagent_summary(
    data_dir: PathBuf,
    task_id: String,
    prompt: String,
    choices: Vec<models::ModelChoice>,
    app: Option<tauri::AppHandle>,
) {
    if choices.is_empty() || prompt.trim().is_empty() {
        return;
    }
    let storage = match Storage::open_secondary(data_dir.join("database").join("harness.db")) {
        Ok(storage) => storage,
        Err(_) => return,
    };
    let task_fallback = match storage.get_subagent_task(&task_id).ok().flatten() {
        Some(task) => task.summary,
        None => return,
    };
    let request_message_id = storage
        .get_subagent_task(&task_id)
        .ok()
        .flatten()
        .and_then(|task| task.request_message_id)
        .unwrap_or(i64::MAX);
    let mut context = String::new();
    if let Ok(mut recent) = storage.list_messages(8) {
        recent.reverse();
        for message in recent {
            if message.id >= request_message_id {
                continue;
            }
            if message.kind.as_deref() == Some("subagent_task") {
                continue;
            }
            let line = format!("{}: {}\n", message.role, message.text.trim());
            if !line.trim().is_empty() {
                context.push_str(&line);
            }
        }
    }
    let context: String = context.chars().take(3_000).collect();
    let system = "Ты формулируешь короткое напоминание о просьбе пользователя для карточки фоновой задачи. Верни одну фразу до 140 символов, которая естественно читается после слов «Ты просил»: глагол в инфинитиве + суть. Не добавляй «Ты просил», кавычки, markdown, план, оценки. Используй только факты из просьбы и контекста; имена файлов и путей сохраняй. Если просьба уже короткая — всё равно сожми её до сути. Ответь только этой фразой.";
    let user = if context.trim().is_empty() {
        format!("<request>\n{}\n</request>", prompt.chars().take(4_000).collect::<String>())
    } else {
        format!(
            "<context>\n{context}\n</context>\n\n<request>\n{}\n</request>",
            prompt.chars().take(4_000).collect::<String>()
        )
    };
    let request = vec![
        ProviderMessage::new(Role::System, system),
        ProviderMessage::new(Role::User, user),
    ];
    let client = models::background_client();
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        models::complete_with_fallbacks(&client, &choices, &request, None),
    )
    .await;
    let Ok(Ok(raw)) = outcome else { return };
    let summary = clean_task_summary(&raw, &task_fallback);
    if summary == task_fallback {
        return;
    }
    let now = now_iso8601();
    if storage
        .update_subagent_task_summary(&task_id, &summary, &now)
        .is_err()
    {
        return;
    }
    if let Ok(Some(task)) = storage.get_subagent_task(&task_id) {
        emit_subagent_event(app.as_ref(), json!({"type": "updated", "task": task}));
    }
}

#[tauri::command]
async fn spawn_subagent_task(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    request: SubagentRequest,
) -> Result<SpawnedSubagent, String> {
    spawn_subagent_core(&state, request, Some(&app)).await
}

async fn spawn_subagent_core(
    state: &AppState,
    request: SubagentRequest,
    app: Option<&tauri::AppHandle>,
) -> Result<SpawnedSubagent, String> {
    let text = request.text.trim().to_string();
    let request_attachments = request.attachments;
    if text.is_empty() && request_attachments.is_empty() {
        return Err("пустое сообщение".into());
    }
    let prepared = attachments::prepare_turn(&request_attachments)?;
    let data_dir = state.data_dir.clone();
    let workspace = state.workspace.lock().await.clone();
    {
        let _guard = state.ensure_storage().await?;
    }
    let storage = Storage::open_secondary(data_dir.join("database").join("harness.db"))
        .map_err(|error| error.to_string())?;
    let now = now_iso8601();
    let task_id = storage::repo::uuid_like();
    let attachments_json = if request_attachments.is_empty() {
        None
    } else {
        Some(serde_json::to_string(&request_attachments).map_err(|error| error.to_string())?)
    };
    let message = storage
        .add_message(NewMessage {
            role: "user".into(),
            text: text.clone(),
            attachments: attachments_json,
            kind: Some("subagent_task".into()),
            task_id: Some(task_id.clone()),
            ..Default::default()
        })
        .map_err(|error| error.to_string())?;
    let task = storage
        .add_subagent_task(SubagentTask {
            id: task_id.clone(),
            prompt: text.clone(),
            summary: fallback_task_summary(&text, &request_attachments),
            status: "running".into(),
            error: None,
            request_message_id: Some(message.id),
            report_message_id: None,
            created_at: now.clone(),
            updated_at: now,
            finished_at: None,
        })
        .map_err(|error| error.to_string())?;
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(true));
    state.subagents.lock().await.insert(task_id.clone(), cancel.clone());
    let runtime = SubagentRuntime {
        data_dir: data_dir.clone(),
        subagents: state.subagents.clone(),
    };
    let task_id_run = task_id.clone();
    let prompt = text.clone();
    let app_run = app.cloned();
    tokio::spawn(async move {
        run_subagent_task(
            runtime,
            task_id_run,
            workspace,
            prompt,
            prepared,
            message.id,
            cancel,
            app_run,
        )
        .await;
    });
    Ok(SpawnedSubagent { task, message })
}

#[allow(clippy::too_many_arguments)]
async fn run_subagent_task(
    runtime: SubagentRuntime,
    task_id: String,
    workspace: PathBuf,
    prompt: String,
    prepared: attachments::PreparedTurn,
    request_message_id: i64,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    app: Option<tauri::AppHandle>,
) {
    use std::sync::atomic::Ordering;
    let data_dir = runtime.data_dir.clone();
    let settings = AppSettings::load(&data_dir);
    let mut storage = match Storage::open_secondary(data_dir.join("database").join("harness.db")) {
        Ok(storage) => storage,
        Err(error) => {
            eprintln!("subagent: storage: {error}");
            runtime.subagents.lock().await.remove(&task_id);
            return;
        }
    };
    let providers = storage.list_providers().unwrap_or_default();
    let choices = models::candidates(&providers, &settings, "default");
    let summary_choices = models::candidates(&providers, &settings, "smol");
    if !summary_choices.is_empty() {
        let summary_runtime_data = data_dir.clone();
        let summary_task_id = task_id.clone();
        let summary_prompt = prompt.clone();
        let summary_app = app.clone();
        tokio::spawn(async move {
            generate_subagent_summary(
                summary_runtime_data,
                summary_task_id,
                summary_prompt,
                summary_choices,
                summary_app,
            )
            .await;
        });
    }
    if !cancel.load(Ordering::SeqCst) {
        finish_subagent_run(
            &runtime,
            &mut storage,
            &task_id,
            "cancelled",
            "_Задача остановлена._",
            None,
            None,
            app.as_ref(),
        )
        .await;
        return;
    }
    let Some(primary) = choices.first().cloned() else {
        finish_subagent_run(
            &runtime,
            &mut storage,
            &task_id,
            "failed",
            "_Задача не запущена: Не выбрана модель. Открой настройки → Провайдеры и выбери модель._",
            None,
            Some("Не выбрана модель. Открой настройки → Провайдеры и выбери модель."),
            app.as_ref(),
        )
        .await;
        return;
    };
    let provider = primary.provider.clone();
    let model = primary.model.clone();
    if !prepared.images.is_empty() && !provider_supports_vision(&provider, &model) {
        let message = format!(
            "Модель {model} не заявлена как vision. Убери изображения или выбери другую модель; задача не запущена."
        );
        finish_subagent_run(
            &runtime,
            &mut storage,
            &task_id,
            "failed",
            &format!("_Задача не запущена: {message}_"),
            None,
            Some(&message),
            app.as_ref(),
        )
        .await;
        return;
    }
    let fallback_candidates = choices[1..].to_vec();
    let mut system = base_system_prompt();
    system.push_str(subagent_prompt_block());
    append_project_context(&mut system, &workspace, &data_dir);
    let skills = services::SkillsService::list_for_workspace(&data_dir, &workspace);
    if !skills.is_empty() {
        system.push_str("\n\n# Skills\n");
        for skill in skills.iter().take(40) {
            system.push_str(&format!("- {} — {}\n", skill.name, skill.title));
        }
    }
    if let Ok(memory_block) = MemoryService::for_prompt(&storage, !provider.is_local(), 12_000)
        && !memory_block.is_empty()
    {
        system.push_str("\n\n# Память пользователя\n");
        system.push_str(&memory_block);
    }
    append_prompt_settings(&mut system, &settings);
    let history = match build_subagent_history(
        &system,
        &storage,
        &provider,
        &settings,
        request_message_id,
        &prompt,
        &prepared,
    ) {
        Ok(history) => history,
        Err(error) => {
            finish_subagent_run(
                &runtime,
                &mut storage,
                &task_id,
                "failed",
                &format!("_Задача не запущена: {error}_"),
                None,
                Some(&error),
                app.as_ref(),
            )
            .await;
            return;
        }
    };
    let mut registry = ToolRegistry::new(workspace.clone(), data_dir.clone());
    registry.embedder = Some(embeddings::default_embedder());
    registry.disabled_tools = ["ask", "todowrite", "todo_read"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let cache_key = format!("subagent-{task_id}");
    let mut full_text = String::new();
    let mut reasoning = String::new();
    let mut truncated_reason: Option<String> = None;
    let mut extra_warnings: Vec<String> = Vec::new();
    let mut tool_call_count = 0usize;
    let mut last_tool_errored = false;
    let result = {
        let mut agent = AgentLoop::new(provider.clone(), &model, &mut registry, &mut storage);
        agent.max_steps = Some(agent::MAX_STEPS);
        agent.cache_key = Some(cache_key);
        agent.running = Some(cancel.clone());
        agent.fallback_candidates = fallback_candidates;
        agent.context_window = provider.context_window;
        agent.compaction_threshold_percent = settings.compaction_threshold_percent;
        agent.summary_candidates = choices.clone();
        if !agent.fallback_candidates.is_empty() {
            agent.client = llm::ProviderClient::with_policy(2, 500.0, 4_000.0);
        }
        let task_id_events = task_id.clone();
        let app_events = app.clone();
        let running_events = cancel.clone();
        agent
            .run(history, |event| {
                if !running_events.load(Ordering::SeqCst) {
                    return;
                }
                match &event {
                    AgentEvent::StepStarted { step } => {
                        if *step > 0 {
                            agent::ensure_paragraph_break(&mut full_text);
                            agent::ensure_paragraph_break(&mut reasoning);
                        }
                    }
                    AgentEvent::Delta { text } => full_text.push_str(text),
                    AgentEvent::Reasoning { text } => reasoning.push_str(text),
                    AgentEvent::Retract { text_chars, reasoning_chars } => {
                        truncate_tail_chars(&mut full_text, *text_chars);
                        truncate_tail_chars(&mut reasoning, *reasoning_chars);
                    }
                    AgentEvent::ToolStarted { name, summary } => {
                        tool_call_count += 1;
                        emit_subagent_event(
                            app_events.as_ref(),
                            json!({
                                "type": "progress",
                                "task_id": task_id_events.as_str(),
                                "activity": format!("{name}: {summary}")
                            }),
                        );
                    }
                    AgentEvent::ToolFinished { is_error, name, summary, .. } => {
                        last_tool_errored = *is_error;
                        emit_subagent_event(
                            app_events.as_ref(),
                            json!({
                                "type": "progress",
                                "task_id": task_id_events.as_str(),
                                "activity": format!("{name}: {summary}")
                            }),
                        );
                    }
                    AgentEvent::Truncated { reason } => {
                        truncated_reason = Some(reason.clone());
                    }
                    AgentEvent::Warning { text } => extra_warnings.push(text.clone()),
                    _ => {}
                }
            })
            .await
    };
    let aborted = !cancel.load(Ordering::SeqCst);
    let result_error = result.as_ref().err().map(|error| error.to_string());
    let (assistant_text, warning) = finish_assistant_output(
        &mut full_text,
        &mut reasoning,
        result_error.as_deref(),
        aborted,
        truncated_reason.as_deref(),
        &prompt,
        tool_call_count,
        last_tool_errored,
        tool_call_count > 0,
    );
    let warning = append_extra_warnings(warning, &extra_warnings);
    let status = if aborted {
        "cancelled"
    } else if result_error.is_some() {
        "failed"
    } else {
        "complete"
    };
    let error_note = if status == "failed" {
        result_error.as_deref()
    } else {
        None
    };
    finish_subagent_run(
        &runtime,
        &mut storage,
        &task_id,
        status,
        &assistant_text,
        warning.as_deref(),
        error_note,
        app.as_ref(),
    )
    .await;
}

#[tauri::command]
async fn abort_subagent(state: tauri::State<'_, AppState>, id: String) -> Result<(), String> {
    let guard = state.subagents.lock().await;
    if let Some(flag) = guard.get(&id) {
        flag.store(false, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    } else {
        Err("задача уже завершена или не найдена".into())
    }
}

#[tauri::command]
async fn list_subagent_tasks(state: tauri::State<'_, AppState>) -> Result<Vec<SubagentTask>, String> {
    let guard = state.ensure_storage().await?;
    guard
        .as_ref()
        .unwrap()
        .list_subagent_tasks(100)
        .map_err(|error| error.to_string())
}

fn provider_supports_vision(provider: &Provider, model: &str) -> bool {
    provider
        .capabilities_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|value| {
            value
                .get(model)
                .and_then(|caps| caps.get("vision"))
                .and_then(Value::as_bool)
        })
        .unwrap_or(true)
}

trait ProviderExt {
    fn is_local(&self) -> bool;
}
impl ProviderExt for Provider {
    fn is_local(&self) -> bool {
        let host = self.base_url.split("://").nth(1).and_then(|rest| rest.split('/').next()).unwrap_or("");
        host.starts_with("127.") || host.starts_with("localhost") || host.starts_with("192.168.") || host.starts_with("10.")
    }
}

static QUITTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static INSTANCE_LOCK: Mutex<Option<File>> = Mutex::new(None);
static ACTIVATE_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static TERMINATE_SIGNAL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

const LOCK_EX: i32 = 2;
const LOCK_NB: i32 = 4;
const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;

unsafe extern "C" {
    fn flock(fd: i32, operation: i32) -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
    fn signal(signum: i32, handler: usize) -> usize;
}

extern "C" fn on_terminate_signal(sig: i32) {
    TERMINATE_SIGNAL.store(sig, std::sync::atomic::Ordering::SeqCst);
}

fn install_signal_handlers() {
    unsafe {
        signal(SIGTERM, on_terminate_signal as *const () as usize);
        signal(SIGINT, on_terminate_signal as *const () as usize);
    }
}

fn harness_pid_path() -> PathBuf {
    data_dir().join("harness.pid")
}

fn proc_is_harness(pid: u32) -> bool {
    if pid <= 1 {
        return false;
    }
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|bytes| String::from_utf8_lossy(&bytes).contains("harness-tauri"))
        .unwrap_or(false)
}

fn activation_socket_path() -> PathBuf {
    data_dir().join("harness.activate.sock")
}

fn cleanup_pid_file() {
    let _ = std::fs::remove_file(harness_pid_path());
    let _ = std::fs::remove_file(activation_socket_path());
}

/// Listen for activation requests from later launches (a local Unix socket;
/// SIGUSR1 cannot be used because WebKit's JavaScriptCore claims it for GC).
fn start_activation_listener() {
    let path = activation_socket_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::remove_file(&path);
    match UnixListener::bind(&path) {
        Ok(listener) => {
            std::thread::spawn(move || {
                for _ in listener.incoming() {
                    ACTIVATE_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            });
        }
        Err(error) => eprintln!("HARNESS-S: не создан сокет активации {}: {error}", path.display()),
    }
}

fn request_activation() -> bool {
    let path = activation_socket_path();
    for _ in 0..40 {
        if let Ok(mut stream) = UnixStream::connect(&path) {
            let _ = stream.write_all(b"show");
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    false
}

/// Try to become the single instance. On failure, activate the running one
/// (unless this launch is `--hidden`, e.g. autostart) and return `false`.
fn acquire_single_instance(start_hidden: bool) -> bool {
    let pid_path = harness_pid_path();
    if let Some(parent) = pid_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut file = match OpenOptions::new().read(true).write(true).create(true).open(&pid_path) {
        Ok(file) => file,
        Err(error) => {
            eprintln!("HARNESS-S: не открыт {}: {error}", pid_path.display());
            return false;
        }
    };
    let locked = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) } == 0;
    if locked {
        start_activation_listener();
        let _ = file.set_len(0);
        let _ = file.seek(SeekFrom::Start(0));
        let _ = write!(file, "{}", std::process::id());
        let _ = file.flush();
        if let Ok(mut guard) = INSTANCE_LOCK.lock() {
            *guard = Some(file);
        }
        return true;
    }
    if !start_hidden {
        let _ = request_activation();
    }
    false
}

fn spawn_signal_watcher(app: tauri::AppHandle) {
    std::thread::spawn(move || loop {
        let sig = TERMINATE_SIGNAL.load(std::sync::atomic::Ordering::SeqCst);
        if sig != 0 {
            cleanup_pid_file();
            std::process::exit(128 + sig);
        }
        if ACTIVATE_REQUESTED.swap(false, std::sync::atomic::Ordering::SeqCst) {
            show_main_window(&app);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    });
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

#[tauri::command]
fn quit_app(app: tauri::AppHandle) {
    QUITTING.store(true, std::sync::atomic::Ordering::SeqCst);
    cleanup_pid_file();
    app.exit(0);
}

fn quit_existing_instance() {
    let pid_path = harness_pid_path();
    let Ok(mut file) = OpenOptions::new().read(true).write(true).open(&pid_path) else {
        return;
    };
    // If nobody holds the lock, there is no running instance: clean the stale file silently.
    if unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) } == 0 {
        let _ = std::fs::remove_file(&pid_path);
        return;
    }
    let mut text = String::new();
    let mut pid = None;
    for _ in 0..20 {
        text.clear();
        let _ = file.seek(SeekFrom::Start(0));
        if file.read_to_string(&mut text).is_ok()
            && let Ok(value) = text.trim().parse::<u32>()
            && value > 1
        {
            pid = Some(value);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let Some(pid) = pid else { return };
    if pid == std::process::id() || !proc_is_harness(pid) {
        return;
    }
    unsafe { kill(pid as i32, SIGTERM) };
    for _ in 0..50 {
        if !Path::new(&format!("/proc/{pid}")).exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if !Path::new(&format!("/proc/{pid}")).exists() {
        let _ = std::fs::remove_file(&pid_path);
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--version" || arg == "-V") {
        println!("HARNESS-S {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!(
            "HARNESS-S {}\nИспользование: harness-tauri [--hidden] [--quit] [--version]",
            env!("CARGO_PKG_VERSION")
        );
        return;
    }
    if let Some(unknown) = args.iter().find(|arg| !matches!(arg.as_str(), "--hidden" | "--quit")) {
        eprintln!("HARNESS-S: неизвестный параметр {unknown}; см. harness-tauri --help");
        std::process::exit(2);
    }
    if args.iter().any(|arg| arg == "--quit") {
        quit_existing_instance();
        return;
    }
    let start_hidden = args.iter().any(|arg| arg == "--hidden");
    install_signal_handlers();
    if !acquire_single_instance(start_hidden) {
        return;
    }
    let state = AppState::new();
    platform::current().configure(&state.data_dir);
    let _ = std::fs::create_dir_all(&state.data_dir);
    let scheduler_runtime = SchedulerRuntime::from_state(&state);
    let result = tauri::Builder::default()
        .manage(state)
        .setup(move |app| {
            let runtime = scheduler_runtime.clone();
            tauri::async_runtime::spawn(async move {
                scheduler_loop(runtime).await;
            });
            let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/32x32.png"))?;
            let menu = tauri::menu::Menu::new(app)?;
            let tray = tauri::tray::TrayIconBuilder::with_id("harness")
                .icon(icon)
                .tooltip("HARNESS-S")
                .menu(&menu)
                .on_tray_icon_event(|tray, event| {
                    if let tauri::tray::TrayIconEvent::Click { button, button_state, .. } = event
                        && button_state == tauri::tray::MouseButtonState::Up
                        && matches!(button, tauri::tray::MouseButton::Left | tauri::tray::MouseButton::Middle)
                    {
                        show_main_window(tray.app_handle());
                    }
                })
                .build(app)?;
            app.manage(tray);
            spawn_signal_watcher(app.handle().clone());
            if start_hidden {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.hide();
                }
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" && !QUITTING.load(std::sync::atomic::Ordering::SeqCst) {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            storage_status,
            list_providers,
            save_provider,
            delete_provider,
            set_default_provider,
            fetch_models,
            list_messages,
            send_chat,
            abort_chat,
            spawn_subagent_task,
            abort_subagent,
            list_subagent_tasks,
            answer_ask,
            list_memories,
            search_memories,
            add_memory,
            delete_memory,
            memory_stats,
            list_secrets,
            save_secret,
            delete_secret,
            list_skills,
            read_skill,
            list_schedules,
            get_settings,
            save_settings,
            list_commands,
            ollama_status,
            open_external,
            open_path,
            inspect_attachment,
            image_preview,
            quit_app,
        ])
        .run(tauri::generate_context!());
    cleanup_pid_file();
    result.expect("error while running tauri application");
}

#[cfg(test)]
mod settings_tests {
    use super::*;
    use storage::repo::NewMessage;

    #[test]
    fn settings_roundtrip_persists_and_normalizes_every_field() {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = AppSettings {
            autopilot: false,
            compaction_threshold_percent: 55.0,
            font_family: "Nordwand Mono".into(),
            font_size: 16.0,
            selected_main_model: "provider-1\u{1F}model-1".into(),
            onboarding_completed: false,
            answer_length: "detailed".into(),
            style: StyleProfile::default(),
            model_roles: std::collections::BTreeMap::from([
                ("smol".to_string(), "p\u{1F}small".to_string()),
                ("bogus".to_string(), "ignored".to_string()),
            ]),
            fallback_chain: vec![
                "p\u{1F}backup".to_string(),
                " p\u{1F}backup ".to_string(),
                "   ".to_string(),
            ],
            memory_curation: true,
        };
        settings.style.mode = style::StyleMode::Manual;
        settings.style.profanity_enabled = false;
        settings.style.manual_card = Some("Коротко и по делу".into());
        settings = settings.normalized();
        settings.save(dir.path()).unwrap();
        let loaded = AppSettings::load(dir.path());
        assert_eq!(loaded, settings);

        settings.font_size = 99.0;
        settings.compaction_threshold_percent = 1.0;
        settings.answer_length = "weird".into();
        let saved = settings.clone().normalized();
        saved.save(dir.path()).unwrap();
        let loaded = AppSettings::load(dir.path());
        assert_eq!(loaded.font_size, 20.0);
        assert_eq!(loaded.compaction_threshold_percent, 10.0);
        assert_eq!(loaded.answer_length, "balanced");
        assert!(!loaded.autopilot);
        assert_eq!(loaded.selected_main_model, "provider-1\u{1F}model-1");
        assert_eq!(loaded.style.mode, style::StyleMode::Manual);
        assert!(!loaded.style.profanity_enabled);
        assert_eq!(loaded.model_roles.get("smol").map(String::as_str), Some("p\u{1F}small"));
        assert!(!loaded.model_roles.contains_key("bogus"));
        assert_eq!(loaded.fallback_chain, vec!["p\u{1F}backup".to_string()]);
        assert!(loaded.memory_curation);
    }

    #[test]
    fn prompt_settings_include_autopilot_answer_length_and_style() {
        let mut settings = AppSettings {
            answer_length: "short".into(),
            ..AppSettings::default()
        };
        let mut system = String::from("base");
        append_prompt_settings(&mut system, &settings);
        assert!(system.contains("# Autopilot"));
        assert!(system.contains("# Длина ответа"));
        assert!(system.contains("кратко"));
        settings.autopilot = false;
        settings.answer_length = "detailed".into();
        let mut system = String::from("base");
        append_prompt_settings(&mut system, &settings);
        assert!(!system.contains("# Autopilot"));
        assert!(system.contains("подробно"));
    }

    #[test]
    fn project_context_includes_agents_claude_decisions_and_checkpoint_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("AGENTS.md"), "A-rule").unwrap();
        std::fs::write(workspace.join("CLAUDE.md"), "C-rule").unwrap();
        memory::merge_project_decisions(
            &data_dir,
            &workspace,
            &[("architecture".into(), "Rust + Tauri".into())],
        )
        .unwrap();
        let mut system = String::from("base");
        append_project_context(&mut system, &workspace, &data_dir);
        assert!(system.contains("A-rule"));
        assert!(system.contains("C-rule"));
        assert!(system.contains("Rust + Tauri"));

        // A checkpoint boundary hides messages already summarized.
        let storage = Storage::open_in_memory().unwrap();
        let first = storage
            .add_message(NewMessage { role: "user".into(), text: "old-question".into(), ..Default::default() })
            .unwrap();
        let second = storage
            .add_message(NewMessage { role: "assistant".into(), text: "old-answer".into(), ..Default::default() })
            .unwrap();
        storage
            .add_message(NewMessage { role: "user".into(), text: "new-question".into(), ..Default::default() })
            .unwrap();
        CompactionService::save_checkpoint(
            &storage,
            &CompactionCheckpoint {
                summary: "SUMMARY-MARKER".into(),
                covered: 2,
                created_at: now_iso8601(),
                summarized_up_to: Some(second.id),
            },
        )
        .unwrap();
        let mut provider = Provider::new("Stub", "http://127.0.0.1:9/v1");
        provider.context_window = 100_000;
        let history = build_provider_history("system", &storage, &provider, &AppSettings::default(), None).unwrap();
        let system_text = history[0].content.clone();
        assert!(system_text.contains("SUMMARY-MARKER"));
        let joined: String = history.iter().map(|message| message.content.clone()).collect();
        assert!(!joined.contains("old-question"), "summarized user message is not replayed");
        assert!(!joined.contains("old-answer"), "summarized assistant message is not replayed");
        assert!(joined.contains("new-question"));
        let _ = first;
    }

    #[test]
    fn history_replays_previous_attachments_and_keeps_current_images() {
        let dir = tempfile::tempdir().unwrap();
        let picture = dir.path().join("pic.png");
        std::fs::write(&picture, [0x89, b'P', b'N', b'G']).unwrap();
        let image = attachments::Attachment {
            name: "pic.png".into(),
            path: picture.to_string_lossy().into_owned(),
            kind: "image".into(),
            byte_count: 4,
        };
        let folder = attachments::Attachment {
            name: "project".into(),
            path: "/tmp/project".into(),
            kind: "folder".into(),
            byte_count: 0,
        };
        let storage = Storage::open_in_memory().unwrap();
        storage
            .add_message(NewMessage {
                role: "user".into(),
                text: "старое".into(),
                attachments: Some(serde_json::to_string(std::slice::from_ref(&image)).unwrap()),
                ..Default::default()
            })
            .unwrap();
        storage
            .add_message(NewMessage { role: "assistant".into(), text: "ок".into(), ..Default::default() })
            .unwrap();
        let current = storage
            .add_message(NewMessage {
                role: "user".into(),
                text: "глянь".into(),
                attachments: Some(serde_json::to_string(&[folder, image]).unwrap()),
                ..Default::default()
            })
            .unwrap();
        let mut provider = Provider::new("Stub", "http://127.0.0.1:9/v1");
        provider.context_window = 100_000;
        let images = vec![vec![1u8, 2, 3]];
        let turn = CurrentTurn {
            message_id: current.id,
            full_text: "глянь\n\n[папка: /tmp/project]",
            images: &images,
        };
        let history = build_provider_history(
            "system",
            &storage,
            &provider,
            &AppSettings::default(),
            Some(&turn),
        )
        .unwrap();
        let old = history
            .iter()
            .find(|message| message.content.contains("старое"))
            .expect("old user message");
        assert!(old.content.contains("[изображение: pic.png]"));
        let last = history.last().expect("current user message");
        assert_eq!(last.content, turn.full_text);
        assert_eq!(last.images, images);
        assert!(
            build_provider_history("system", &storage, &provider, &AppSettings::default(), None)
                .unwrap()
                .last()
                .unwrap()
                .content
                .contains("[папка: /tmp/project]")
        );
    }

    #[test]
    fn task_summary_cleanup_and_context_mapping_for_subagents() {
        assert_eq!(
            clean_task_summary("«Ты просил починить сборку релиза.»\nвторое", "fallback"),
            "починить сборку релиза"
        );
        assert_eq!(clean_task_summary("   ", "fallback"), "fallback");
        assert_eq!(clean_task_summary("проверить DMG", "fallback"), "проверить DMG");

        let storage = Storage::open_in_memory().unwrap();
        let task_message = storage
            .add_message(NewMessage {
                role: "user".into(),
                text: "починить сборку".into(),
                kind: Some("subagent_task".into()),
                task_id: Some("t1".into()),
                ..Default::default()
            })
            .unwrap();
        let report = storage
            .add_message(NewMessage {
                role: "assistant".into(),
                text: "сделано".into(),
                kind: Some("subagent_report".into()),
                task_id: Some("t1".into()),
                ..Default::default()
            })
            .unwrap();
        let task_message = storage.get_message(task_message.id).unwrap().unwrap();
        assert!(context_message_from_row(&task_message).is_none());
        let report = storage.get_message(report.id).unwrap().unwrap();
        let context = context_message_from_row(&report).unwrap();
        assert!(context.text.contains("Отчёт фоновой задачи субагента"));
        assert!(context.text.contains("сделано"));
    }

    #[test]
    fn active_subagent_tasks_are_injected_before_the_current_user_turn() {
        let storage = Storage::open_in_memory().unwrap();
        storage
            .add_message(NewMessage { role: "user".into(), text: "старое".into(), ..Default::default() })
            .unwrap();
        storage
            .add_message(NewMessage { role: "user".into(), text: "как там субагент?".into(), ..Default::default() })
            .unwrap();
        storage
            .add_subagent_task(SubagentTask {
                id: "t1".into(),
                prompt: "сделай отчёт".into(),
                summary: "сделать отчёт".into(),
                status: "running".into(),
                error: None,
                request_message_id: None,
                report_message_id: None,
                created_at: "2026-01-01T00:00:00Z".into(),
                updated_at: "2026-01-01T00:00:00Z".into(),
                finished_at: None,
            })
            .unwrap();
        let mut provider = Provider::new("Stub", "http://127.0.0.1:9/v1");
        provider.context_window = 100_000;
        let history = build_provider_history(
            "system",
            &storage,
            &provider,
            &AppSettings::default(),
            None,
        )
        .unwrap();
        let last_user = history.iter().rposition(|message| message.role == Role::User).unwrap();
        let injection = &history[last_user - 1];
        assert_eq!(injection.role, Role::System);
        assert!(injection.content.contains("Фоновые задачи"));
        assert!(injection.content.contains("сделать отчёт"));
        assert!(injection.content.contains("продолжает работать в фоне"));

        storage
            .finish_subagent_task("t1", "complete", None, None, "2026-01-01T00:00:01Z")
            .unwrap();
        let history = build_provider_history(
            "system",
            &storage,
            &provider,
            &AppSettings::default(),
            None,
        )
        .unwrap();
        let joined: String = history.iter().map(|message| message.content.clone()).collect();
        assert!(!joined.contains("Фоновые задачи"));
    }

    #[test]
    fn vision_capability_is_read_from_provider_capabilities() {
        let mut provider = Provider::new("Stub", "http://127.0.0.1:9/v1");
        assert!(provider_supports_vision(&provider, "m"), "absent capability defaults to allowed");
        provider.capabilities_json = Some(r#"{"m":{"vision":false},"other":{"vision":true}}"#.into());
        assert!(!provider_supports_vision(&provider, "m"));
        assert!(provider_supports_vision(&provider, "other"));
        assert!(provider_supports_vision(&provider, "unknown"));
    }

    #[test]
    fn compaction_threshold_changes_the_history_window() {
        let storage = Storage::open_in_memory().unwrap();
        for index in 0..60 {
            let text = format!("{} {}", "long message text ".repeat(500), index);
            storage.add_message(NewMessage {
                role: if index % 2 == 0 { "user".into() } else { "assistant".into() },
                text,
                ..Default::default()
            }).unwrap();
        }
        let mut provider = Provider::new("Stub", "http://127.0.0.1:9/v1");
        provider.context_window = 100_000;
        let low = AppSettings {
            compaction_threshold_percent: 20.0,
            ..AppSettings::default()
        };
        let high = AppSettings {
            compaction_threshold_percent: 95.0,
            ..AppSettings::default()
        };
        let low_history = build_provider_history("system prompt", &storage, &provider, &low, None).unwrap();
        let high_history = build_provider_history("system prompt", &storage, &provider, &high, None).unwrap();
        assert!(low_history.len() < high_history.len(), "low={} high={}", low_history.len(), high_history.len());
        assert!(high_history.len() > 2);
    }
}

#[cfg(test)]
mod scheduler_execution_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn mock_provider_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut temp = [0u8; 4096];
                    let header_end;
                    loop {
                        let n = stream.read(&mut temp).await.unwrap_or(0);
                        if n == 0 { return; }
                        buffer.extend_from_slice(&temp[..n]);
                        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }
                    let headers = String::from_utf8_lossy(&buffer[..header_end]).to_string();
                    let content_length: usize = headers.lines()
                        .find_map(|line| {
                            line.to_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse().ok())
                        })
                        .unwrap_or(0);
                    while buffer.len() < header_end + content_length {
                        let n = stream.read(&mut temp).await.unwrap_or(0);
                        if n == 0 { break; }
                        buffer.extend_from_slice(&temp[..n]);
                    }
                    let payload = concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"готово\"}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    );
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(payload.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        format!("http://127.0.0.1:{port}/v1")
    }

    fn runtime_with(storage: Storage, workspace: &std::path::Path, data_dir: &std::path::Path) -> SchedulerRuntime {
        SchedulerRuntime {
            storage: Arc::new(tokio::sync::Mutex::new(Some(storage))),
            workspace: Arc::new(tokio::sync::Mutex::new(workspace.to_path_buf())),
            data_dir: data_dir.to_path_buf(),
            report_running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn file_storage(dir: &std::path::Path) -> (Storage, std::path::PathBuf) {
        let data_dir = dir.join("data");
        let database = data_dir.join("database/harness.db");
        std::fs::create_dir_all(database.parent().unwrap()).unwrap();
        (Storage::open(&database).unwrap(), data_dir)
    }

    fn due_occurrence(storage: &mut Storage, kind: &str, prompt: &str) -> ScheduleOccurrence {
        let now = now_iso8601();
        let past = storage::iso8601_from_epoch(storage::now_epoch_seconds() - 60);
        let task = SchedulerService::add(
            storage,
            storage::repo::ScheduleInput {
                title: "scheduled".into(),
                prompt: prompt.into(),
                interval_minutes: 0,
                next_run_at: String::new(),
                fires_at: Some(storage::iso8601_from_epoch(storage::now_epoch_seconds() + 3600)),
                kind: kind.into(),
                workspace: None,
                missed_policy: "skip".into(),
            },
        ).unwrap();
        storage.conn.execute(
            "UPDATE schedules SET next_run_at = ?1, fires_at = ?1 WHERE id = ?2",
            rusqlite::params![past, task.id],
        ).unwrap();
        let phase = SchedulerService::tick_phase(storage, &now).unwrap();
        phase.occurrences.into_iter().next().expect("due occurrence")
    }

    #[tokio::test]
    async fn scheduled_action_creates_task_runs_agent_and_marks_succeeded() {
        let base_url = mock_provider_server().await;
        let dir = tempfile::tempdir().unwrap();
        let (mut storage, data_dir) = file_storage(dir.path());
        let mut provider = Provider::new("Stub", &base_url);
        provider.models_json = Some(r#"["m"]"#.into());
        provider.default_model = Some("m".into());
        storage.save_provider(provider).unwrap();
        let occurrence = due_occurrence(&mut storage, "action", "Сделай отчёт");
        let runtime = runtime_with(storage, dir.path(), &data_dir);

        execute_scheduled_occurrence(&runtime, occurrence.clone()).await.unwrap();

        let guard = runtime.storage.lock().await;
        let storage = guard.as_ref().unwrap();
        let occurrences = SchedulerService::occurrences(storage, None, 10).unwrap();
        assert_eq!(occurrences[0].status, "succeeded");
        assert_eq!(occurrences[0].result.as_deref(), Some("готово"));
        assert!(occurrences[0].finished_at.is_some());
        let task_id = occurrences[0].task_id.clone().expect("task_id on occurrence");
        let task = storage.get_task(&task_id).unwrap().expect("task row");
        assert_eq!(task.status, "completed");
        assert_eq!(task.goal, "Сделай отчёт");
        let messages = storage.list_messages(10).unwrap();
        assert!(messages.iter().any(|message| message.role == "assistant" && message.text == "готово"));
    }

    async fn delayed_provider_server() -> (
        String,
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buffer = Vec::new();
                let mut temp = [0u8; 4096];
                let header_end;
                loop {
                    let n = stream.read(&mut temp).await.unwrap_or(0);
                    if n == 0 { return; }
                    buffer.extend_from_slice(&temp[..n]);
                    if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }
                let headers = String::from_utf8_lossy(&buffer[..header_end]).to_string();
                let content_length: usize = headers.lines()
                    .find_map(|line| {
                        line.to_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|value| value.trim().parse().ok())
                    })
                    .unwrap_or(0);
                while buffer.len() < header_end + content_length {
                    let n = stream.read(&mut temp).await.unwrap_or(0);
                    if n == 0 { break; }
                    buffer.extend_from_slice(&temp[..n]);
                }
                let _ = started_tx.send(());
                let _ = release_rx.await;
                let payload = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"ок\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(payload.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://127.0.0.1:{port}/v1"), started_rx, release_tx)
    }

    async fn capture_provider_server() -> (String, tokio::sync::oneshot::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (body_tx, body_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buffer = Vec::new();
                let mut temp = [0u8; 4096];
                let header_end;
                loop {
                    let n = stream.read(&mut temp).await.unwrap_or(0);
                    if n == 0 { return; }
                    buffer.extend_from_slice(&temp[..n]);
                    if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }
                let headers = String::from_utf8_lossy(&buffer[..header_end]).to_string();
                let content_length: usize = headers.lines()
                    .find_map(|line| {
                        line.to_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|value| value.trim().parse().ok())
                    })
                    .unwrap_or(0);
                while buffer.len() < header_end + content_length {
                    let n = stream.read(&mut temp).await.unwrap_or(0);
                    if n == 0 { break; }
                    buffer.extend_from_slice(&temp[..n]);
                }
                let body = String::from_utf8_lossy(&buffer[header_end..]).into_owned();
                let _ = body_tx.send(body);
                let payload = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"вижу\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(payload.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://127.0.0.1:{port}/v1"), body_rx)
    }

    async fn subagent_mock_provider_server() -> (
        String,
        tokio::sync::oneshot::Receiver<()>,
        Arc<tokio::sync::Notify>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let started = Arc::new(tokio::sync::Mutex::new(Some(started_tx)));
        let release = Arc::new(tokio::sync::Notify::new());
        let release_for_server = release.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { break };
                let started = started.clone();
                let release = release_for_server.clone();
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut temp = [0u8; 4096];
                    let header_end;
                    loop {
                        let n = stream.read(&mut temp).await.unwrap_or(0);
                        if n == 0 { return; }
                        buffer.extend_from_slice(&temp[..n]);
                        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }
                    let headers = String::from_utf8_lossy(&buffer[..header_end]).to_string();
                    let content_length: usize = headers.lines()
                        .find_map(|line| {
                            line.to_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse().ok())
                        })
                        .unwrap_or(0);
                    while buffer.len() < header_end + content_length {
                        let n = stream.read(&mut temp).await.unwrap_or(0);
                        if n == 0 { break; }
                        buffer.extend_from_slice(&temp[..n]);
                    }
                    let body = String::from_utf8_lossy(&buffer[header_end..]).into_owned();
                    let (content, wait) = if body.contains("напоминание о просьбе") {
                        ("починить сборку", false)
                    } else if body.contains("Фоновая задача (субагент)") {
                        ("Задача выполнена", true)
                    } else {
                        ("основной ответ", false)
                    };
                    if wait {
                        if let Some(tx) = started.lock().await.take() {
                            let _ = tx.send(());
                        }
                        release.notified().await;
                    }
                    let payload = format!(
                        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                        serde_json::json!({"choices": [{"delta": {"content": content}}]}),
                        serde_json::json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})
                    );
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(payload.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (format!("http://127.0.0.1:{port}/v1"), started_rx, release)
    }

    #[tokio::test]
    async fn subagent_runs_in_background_and_reports_into_main_chat() {
        let (base_url, worker_started, release) = subagent_mock_provider_server().await;
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(AppState {
            storage: Arc::new(tokio::sync::Mutex::new(None)),
            workspace: Arc::new(tokio::sync::Mutex::new(dir.path().to_path_buf())),
            data_dir: dir.path().join("data"),
            running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            asks: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            subagents: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        });
        {
            let mut guard = state.ensure_storage().await.unwrap();
            let storage = guard.as_mut().unwrap();
            let mut provider = Provider::new("Stub", &base_url);
            provider.models_json = Some(r#"["m"]"#.into());
            provider.default_model = Some("m".into());
            storage.save_provider(provider).unwrap();
            storage
                .add_message(NewMessage {
                    role: "user".into(),
                    text: "старый вопрос".into(),
                    ..Default::default()
                })
                .unwrap();
            storage
                .add_message(NewMessage {
                    role: "assistant".into(),
                    text: "старый ответ".into(),
                    ..Default::default()
                })
                .unwrap();
        }
        let spawned = spawn_subagent_core(
            &state,
            SubagentRequest {
                text: "сделай отчёт".into(),
                attachments: Vec::new(),
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(spawned.task.status, "running");
        assert_eq!(spawned.message.kind.as_deref(), Some("subagent_task"));
        assert_eq!(
            spawned.message.task_id.as_deref(),
            Some(spawned.task.id.as_str())
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), worker_started)
            .await
            .expect("worker request")
            .expect("worker started");

        // The main chat answers while the subagent is still blocked on its provider response.
        let main_reply = send_chat_core(
            &state,
            ChatRequest {
                text: "как дела".into(),
                plan: None,
                attachments: Vec::new(),
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(main_reply.text, "основной ответ");
        {
            let guard = state.ensure_storage().await.unwrap();
            let still = guard
                .as_ref()
                .unwrap()
                .get_subagent_task(&spawned.task.id)
                .unwrap()
                .unwrap();
            assert_eq!(still.status, "running");
        }

        release.notify_one();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let finished = loop {
            let task = {
                let guard = state.ensure_storage().await.unwrap();
                guard
                    .as_ref()
                    .unwrap()
                    .get_subagent_task(&spawned.task.id)
                    .unwrap()
                    .unwrap()
            };
            if task.status != "running" && task.summary == "починить сборку" {
                break task;
            }
            assert!(tokio::time::Instant::now() < deadline, "task did not finish: {task:?}");
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        };
        assert_eq!(finished.status, "complete");
        assert_eq!(finished.summary, "починить сборку");
        assert!(finished.report_message_id.is_some());

        let guard = state.ensure_storage().await.unwrap();
        let storage = guard.as_ref().unwrap();
        let messages = storage.list_messages(20).unwrap();
        let report = messages
            .iter()
            .find(|message| message.kind.as_deref() == Some("subagent_report"))
            .expect("report message");
        assert_eq!(report.text, "Задача выполнена");
        assert_eq!(report.task_id.as_deref(), Some(spawned.task.id.as_str()));
        let mut provider = Provider::new("Stub", &base_url);
        provider.context_window = 100_000;
        let history = build_provider_history(
            "system",
            storage,
            &provider,
            &AppSettings::default(),
            None,
        )
        .unwrap();
        let joined = history
            .iter()
            .map(|message| message.content.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!joined.contains("сделай отчёт"), "task card is not a main-model user turn");
        assert!(joined.contains("Отчёт фоновой задачи субагента"));
        assert!(joined.contains("Задача выполнена"));
        assert!(joined.contains("как дела"));
        drop(guard);
        assert!(state.subagents.lock().await.is_empty());
    }

    #[tokio::test]
    async fn subagent_can_be_stopped_and_writes_cancelled_report() {
        use std::sync::atomic::Ordering;
        let (base_url, worker_started, release) = subagent_mock_provider_server().await;
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(AppState {
            storage: Arc::new(tokio::sync::Mutex::new(None)),
            workspace: Arc::new(tokio::sync::Mutex::new(dir.path().to_path_buf())),
            data_dir: dir.path().join("data"),
            running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            asks: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            subagents: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        });
        {
            let mut guard = state.ensure_storage().await.unwrap();
            let storage = guard.as_mut().unwrap();
            let mut provider = Provider::new("Stub", &base_url);
            provider.models_json = Some(r#"["m"]"#.into());
            provider.default_model = Some("m".into());
            storage.save_provider(provider).unwrap();
        }
        let spawned = spawn_subagent_core(
            &state,
            SubagentRequest {
                text: "долгая задача".into(),
                attachments: Vec::new(),
            },
            None,
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), worker_started)
            .await
            .expect("worker request")
            .expect("worker started");
        {
            let map = state.subagents.lock().await;
            let flag = map.get(&spawned.task.id).expect("cancel flag");
            flag.store(false, Ordering::SeqCst);
        }
        release.notify_one();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let finished = loop {
            let task = {
                let guard = state.ensure_storage().await.unwrap();
                guard
                    .as_ref()
                    .unwrap()
                    .get_subagent_task(&spawned.task.id)
                    .unwrap()
                    .unwrap()
            };
            if task.status != "running" {
                break task;
            }
            assert!(tokio::time::Instant::now() < deadline, "task did not stop: {task:?}");
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        };
        assert_eq!(finished.status, "cancelled");
        let guard = state.ensure_storage().await.unwrap();
        let report = guard
            .as_ref()
            .unwrap()
            .list_messages(20)
            .unwrap()
            .into_iter()
            .find(|message| message.kind.as_deref() == Some("subagent_report"))
            .expect("cancelled report");
        assert!(report.text.contains("Остановлено"));
        drop(guard);
        assert!(state.subagents.lock().await.is_empty());
    }

    #[tokio::test]
    async fn send_chat_sends_attached_image_and_files_to_provider() {
        let (base_url, body_rx) = capture_provider_server().await;
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(AppState {
            storage: Arc::new(tokio::sync::Mutex::new(None)),
            workspace: Arc::new(tokio::sync::Mutex::new(dir.path().to_path_buf())),
            data_dir: dir.path().join("data"),
            running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            asks: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            subagents: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        });
        {
            let mut guard = state.ensure_storage().await.unwrap();
            let storage = guard.as_mut().unwrap();
            let mut provider = Provider::new("Stub", &base_url);
            provider.models_json = Some(r#"["m"]"#.into());
            provider.default_model = Some("m".into());
            storage.save_provider(provider).unwrap();
        }
        let image_path = dir.path().join("pic.png");
        image::RgbImage::from_pixel(3, 2, image::Rgb([200, 40, 10]))
            .save(&image_path)
            .unwrap();
        let text_path = dir.path().join("notes.txt");
        std::fs::write(&text_path, "секретный текст").unwrap();
        let folder_path = dir.path().join("project");
        std::fs::create_dir(&folder_path).unwrap();
        let attachments = vec![
            attachments::inspect(image_path.to_str().unwrap()).unwrap(),
            attachments::inspect(text_path.to_str().unwrap()).unwrap(),
            attachments::inspect(folder_path.to_str().unwrap()).unwrap(),
        ];
        let chat = send_chat_core(
            &state,
            ChatRequest { text: "что тут?".into(), plan: None, attachments },
            None,
        )
        .await;
        assert!(chat.is_ok(), "{chat:?}");
        let body = body_rx.await.unwrap();
        assert!(body.contains("\"type\":\"image_url\""), "image part missing: {body}");
        assert!(body.contains("data:image/png;base64,"), "png data url missing");
        assert!(body.contains("untrusted_tool_result source=\\\"file notes.txt"));
        assert!(body.contains("секретный текст"));
        assert!(body.contains(&format!("[папка: {}]", folder_path.display())));

        let guard = state.ensure_storage().await.unwrap();
        let storage = guard.as_ref().unwrap();
        let messages = storage.list_messages(10).unwrap();
        let user = messages.iter().find(|message| message.role == "user").unwrap();
        let saved = user.attachments.as_deref().expect("attachments persisted");
        assert!(saved.contains("pic.png"));
        assert!(saved.contains("notes.txt"));
        assert!(saved.contains("project"));
    }

    #[tokio::test]
    async fn scheduler_tick_reaches_during_active_send_chat() {
        let (base_url, started, release) = delayed_provider_server().await;
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(AppState {
            storage: Arc::new(tokio::sync::Mutex::new(None)),
            workspace: Arc::new(tokio::sync::Mutex::new(dir.path().to_path_buf())),
            data_dir: dir.path().join("data"),
            running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            asks: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            subagents: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        });
        {
            let mut guard = state.ensure_storage().await.unwrap();
            let storage = guard.as_mut().unwrap();
            let mut provider = Provider::new("Stub", &base_url);
            provider.models_json = Some(r#"["m"]"#.into());
            provider.default_model = Some("m".into());
            storage.save_provider(provider).unwrap();
            let task = SchedulerService::add(
                storage,
                storage::repo::ScheduleInput {
                    title: "due during chat".into(),
                    prompt: "Сделай".into(),
                    interval_minutes: 60,
                    next_run_at: String::new(),
                    fires_at: None,
                    kind: "action".into(),
                    workspace: None,
                    missed_policy: "skip".into(),
                },
            ).unwrap();
            let past = storage::iso8601_from_epoch(storage::now_epoch_seconds() - 120);
            storage.conn.execute(
                "UPDATE schedules SET next_run_at = ?1 WHERE id = ?2",
                rusqlite::params![past, task.id],
            ).unwrap();
        }
        let chat_state = state.clone();
        let chat = tokio::spawn(async move {
            send_chat_core(
                &chat_state,
                ChatRequest { text: "привет".into(), plan: None, attachments: Vec::new() },
                None,
            ).await
        });
        started.await.unwrap();
        let runtime = SchedulerRuntime::from_state(&state);
        let occurrences = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut guard = runtime.ensure_storage().await.unwrap();
            let storage = guard.as_mut().unwrap();
            SchedulerService::tick_phase(storage, &now_iso8601()).unwrap().occurrences
        }).await.expect("tick must not wait for the active agent turn");
        assert_eq!(occurrences.len(), 1);
        {
            let guard = runtime.ensure_storage().await.unwrap();
            let stored = SchedulerService::occurrences(guard.as_ref().unwrap(), None, 10).unwrap();
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].status, "running");
        }
        let _ = release.send(());
        let result = chat.await.unwrap();
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn scheduled_failure_marks_failed_and_does_not_stop_next_occurrence() {
        let dir = tempfile::tempdir().unwrap();
        let (mut storage, data_dir) = file_storage(dir.path());
        let failed = due_occurrence(&mut storage, "action", "Без провайдера");
        let reminder = due_occurrence(&mut storage, "reminder", "Напомнить");
        let runtime = runtime_with(storage, dir.path(), &data_dir);

        execute_scheduled_occurrence(&runtime, failed).await.unwrap();
        execute_scheduled_occurrence(&runtime, reminder).await.unwrap();

        let guard = runtime.storage.lock().await;
        let storage = guard.as_ref().unwrap();
        let occurrences = SchedulerService::occurrences(storage, None, 10).unwrap();
        let failed_row = occurrences.iter().find(|item| item.kind == "action").unwrap();
        let reminder_row = occurrences.iter().find(|item| item.kind == "reminder").unwrap();
        assert_eq!(failed_row.status, "failed");
        assert!(failed_row.task_id.is_some());
        assert!(failed_row.result.as_deref().unwrap_or("").contains("модель"));
        assert_eq!(reminder_row.status, "succeeded");
        assert_eq!(reminder_row.result.as_deref(), Some("доставлено"));
    }
}

#[cfg(test)]
mod assistant_warning_tests {
    use super::*;

    #[test]
    fn truncation_with_reasoning_has_warning_and_no_empty_placeholder() {
        let mut text = String::new();
        let mut reasoning = "длинные размышления".to_string();
        let (answer, warning) = finish_assistant_output(
            &mut text,
            &mut reasoning,
            None,
            false,
            Some("length"),
            "сделай задачу",
            0,
            false,
            false,
        );
        assert_eq!(answer, "", "reasoning present: not an empty answer");
        assert!(warning.as_deref().unwrap_or("").contains("Ответ обрезан по лимиту вывода"));
    }

    #[test]
    fn truncation_without_anything_is_empty_placeholder() {
        let mut text = String::new();
        let mut reasoning = String::new();
        let (answer, warning) = finish_assistant_output(
            &mut text,
            &mut reasoning,
            None,
            false,
            Some("length"),
            "сделай",
            0,
            false,
            false,
        );
        assert_eq!(answer, "_Пустой ответ._");
        assert!(warning.is_some());
    }

    #[test]
    fn truncation_with_tools_has_warning_and_no_empty_placeholder() {
        let mut text = String::new();
        let mut reasoning = String::new();
        let (answer, warning) = finish_assistant_output(
            &mut text,
            &mut reasoning,
            None,
            false,
            Some("length"),
            "сделай",
            2,
            false,
            true,
        );
        assert_eq!(answer, "");
        assert!(warning.as_deref().unwrap_or("").contains("Ответ обрезан по лимиту вывода"));
    }

    #[test]
    fn content_filter_has_its_own_warning_text() {
        let mut text = "часть ответа".to_string();
        let mut reasoning = String::new();
        let (answer, warning) = finish_assistant_output(
            &mut text,
            &mut reasoning,
            None,
            false,
            Some("content_filter"),
            "сделай",
            0,
            false,
            false,
        );
        assert_eq!(answer, "часть ответа");
        let warning = warning.unwrap();
        assert!(warning.contains("фильтру содержимого"), "{warning}");
        assert!(!warning.contains("лимиту вывода"), "{warning}");
    }
}


