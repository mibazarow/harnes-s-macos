pub mod agent;
pub mod commands;
pub mod context;
pub mod embeddings;
pub mod llm;
pub mod memory;
pub mod platform;
pub mod prompts;
pub mod safety;
pub mod services;
pub mod storage;
pub mod style;
pub mod tools;

use agent::{AgentEvent, AgentLoop, CompactionCheckpoint, CompactionService};
use context::ContextMessage;
use llm::{ProviderMessage, Role, ToolCall};
use memory::{MemoryService, SearchFilter};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use storage::repo::{MemoryInput, Message, NewMessage, Provider};
use storage::{data_dir, database_path, now_iso8601, Storage, StorageStatus};
use style::StyleProfile;
use tools::ToolRegistry;

pub struct AppState {
    pub storage: Arc<tokio::sync::Mutex<Option<Storage>>>,
    pub workspace: Arc<tokio::sync::Mutex<PathBuf>>,
    pub data_dir: PathBuf,
    pub running: Arc<std::sync::atomic::AtomicBool>,
}

impl AppState {
    pub fn new() -> Self {
        let dir = data_dir();
        Self {
            storage: Arc::new(tokio::sync::Mutex::new(None)),
            workspace: Arc::new(tokio::sync::Mutex::new(services::workspace_dir(&dir))),
            data_dir: dir,
            running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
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
        }
    }
}

impl AppSettings {
    fn path(data_dir: &Path) -> PathBuf { data_dir.join("config/settings.json") }
    fn load(data_dir: &Path) -> Self {
        std::fs::read_to_string(Self::path(data_dir)).ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }
    fn save(&self, data_dir: &Path) -> Result<(), String> {
        let path = Self::path(data_dir);
        if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
        std::fs::write(path, serde_json::to_string_pretty(self).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())
    }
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
    if provider.api_key.is_empty() {
        if let Ok(Some(old)) = storage.get_provider(&provider.id) {
            provider.api_key = old.api_key;
        }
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
    let mut request = reqwest::Client::builder().timeout(std::time::Duration::from_secs(20)).build().map_err(|e| e.to_string())?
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
    Ok(MemoryService::search_hybrid(storage, Some(&embedder), &query, limit.max(1).min(50), &SearchFilter::default())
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
    Ok(())
}

#[derive(Debug, Deserialize)]
struct ChatRequest {
    text: String,
    plan: Option<bool>,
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
    use tauri::Emitter;
    let text = request.text.trim().to_string();
    if text.is_empty() { return Err("пустое сообщение".into()); }
    let data_dir = state.data_dir.clone();
    let workspace = state.workspace.lock().await.clone();
    let mut settings = AppSettings::load(&data_dir);

    let mut guard = state.ensure_storage().await?;
    let storage = guard.as_mut().unwrap();
    let user = storage.add_message(NewMessage {
        role: "user".into(), text: text.clone(), ..Default::default()
    }).map_err(|e| e.to_string())?;

    // Slash commands are handled locally and never reach a provider.
    if let Some(action) = commands::route(&text) {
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
        let _ = app.emit("chat-event", json!({"type":"delta","text":reply}));
        let _ = app.emit("chat-event", json!({"type":"completed"}));
        return Ok(ChatResult { text: reply, user_id: user.id, assistant_id: assistant.id });
    }

    // Resolve provider/model exactly like ModelSelection: stored raw choice or first default provider.
    let providers = storage.list_providers().map_err(|e| e.to_string())?;
    let (provider, model) = resolve_provider(&providers, &settings.selected_main_model)
        .ok_or("Не выбрана модель. Открой настройки → Провайдеры и выбери модель.")?;

    let mut system = prompts::SYSTEM_PROMPT.to_string();
    if request.plan == Some(true) {
        system.push_str("\n\n# Режим плана\nСейчас режим плана: не меняй файлы и не запускай мутирующие инструменты, только исследуй и предложи план.");
    }
    if let Ok(instructions) = std::fs::read_to_string(workspace.join("AGENTS.md")) {
        let (clipped, omitted) = context::clip_block(&instructions, 6_000);
        system.push_str(&format!("\n\n# Project instructions\n{clipped}\n{}", context::omitted_line(omitted)));
    }
    let skills = services::SkillsService::list(&data_dir);
    if !skills.is_empty() {
        system.push_str("\n\n# Skills\n");
        for skill in skills.iter().take(40) {
            system.push_str(&format!("- {} — {}\n", skill.name, skill.title));
        }
    }
    if let Ok(memory_block) = MemoryService::for_prompt(storage, !provider.is_local(), 12_000) {
        if !memory_block.is_empty() {
            system.push_str("\n\n# Память пользователя\n");
            system.push_str(&memory_block);
        }
    }
    let style_block = settings.style.render(360);
    if !style_block.is_empty() {
        system.push_str("\n\n");
        system.push_str(&style_block);
    }
    settings.style.analyze_sample(&text);
    let _ = settings.save(&data_dir);

    let mut history_messages = storage.list_messages(60).map_err(|e| e.to_string())?;
    history_messages.reverse();
    let mut history = vec![ProviderMessage::new(Role::System, system)];
    for message in history_messages {
        match message.role.as_str() {
            "user" => history.push(ProviderMessage::new(Role::User, message.text)),
            "assistant" if !message.text.is_empty() => history.push(ProviderMessage::new(Role::Assistant, message.text)),
            _ => {}
        }
    }

    let mut registry = ToolRegistry::new(workspace, data_dir.clone());
    registry.embedder = Some(embeddings::default_embedder());
    let mut full_text = String::new();
    let mut reasoning = String::new();
    let mut tool_events: Vec<Value> = Vec::new();
    let cache_key = format!("tauri-{}", std::process::id());
    state.running.store(true, std::sync::atomic::Ordering::SeqCst);
    let result = {
        let mut agent = AgentLoop::new(provider.clone(), &model, &mut registry, storage);
        agent.cache_key = Some(cache_key.clone());
        agent.running = Some(state.running.clone());
        let app_events = app.clone();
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
                AgentEvent::ToolStarted { .. } | AgentEvent::ToolFinished { .. } => {
                    tool_events.push(serde_json::to_value(&event).unwrap_or(Value::Null));
                }
                _ => {}
            }
            let _ = app_events.emit("chat-event", &event);
        }).await
    };
    let aborted = !state.running.load(std::sync::atomic::Ordering::SeqCst);
    state.running.store(false, std::sync::atomic::Ordering::SeqCst);
    let assistant_text = if full_text.trim().is_empty() {
        if aborted {
            "_Остановлено._".to_string()
        } else {
            match result {
                Ok(()) => "_Пустой ответ._".to_string(),
                Err(error) => format!("Ошибка: {error}"),
            }
        }
    } else { full_text };
    let assistant = storage.add_message(NewMessage {
        role: "assistant".into(),
        text: assistant_text.clone(),
        reasoning: if reasoning.is_empty() { None } else { Some(reasoning) },
        run_id: Some(cache_key),
        ..Default::default()
    }).map_err(|e| e.to_string())?;
    if aborted {
        let _ = storage.conn.execute(
            "UPDATE messages SET status = 'cancelled' WHERE id = ?1",
            rusqlite::params![assistant.id],
        );
    }
    if !tool_events.is_empty() {
        let raw = serde_json::to_string(&tool_events).unwrap_or_else(|_| "[]".into());
        let _ = storage.conn.execute("UPDATE messages SET tools = ?1 WHERE id = ?2", rusqlite::params![raw, assistant.id]);
    }
    let _ = app.emit("chat-event", json!({"type":"completed"}));
    let _ = CompactionService::load_checkpoint(storage);
    Ok(ChatResult { text: assistant_text, user_id: user.id, assistant_id: assistant.id })
}

fn resolve_provider<'a>(providers: &'a [Provider], raw_choice: &str) -> Option<(Provider, String)> {
    const SEP: char = '\u{1F}';
    if let Some((provider_id, model)) = raw_choice.split_once(SEP) {
        if let Some(provider) = providers.iter().find(|provider| provider.id == provider_id) {
            let models = provider.models();
            if models.contains(&model.to_string()) || provider.default_model.as_deref() == Some(model) {
                return Some((provider.clone(), model.to_string()));
            }
        }
    }
    let provider = providers.iter().find(|provider| provider.is_default).or_else(|| providers.first())?;
    let models = provider.models();
    let model = provider.default_model.clone().or_else(|| models.first().cloned())?;
    if model.is_empty() { None } else { Some((provider.clone(), model)) }
}

trait ProviderExt {
    fn models(&self) -> Vec<String>;
    fn is_local(&self) -> bool;
}
impl ProviderExt for Provider {
    fn models(&self) -> Vec<String> {
        self.models_json.as_deref()
            .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
            .unwrap_or_default()
    }
    fn is_local(&self) -> bool {
        let host = self.base_url.split("://").nth(1).and_then(|rest| rest.split('/').next()).unwrap_or("");
        host.starts_with("127.") || host.starts_with("localhost") || host.starts_with("192.168.") || host.starts_with("10.")
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let state = AppState::new();
    tauri::Builder::default()
        .manage(state)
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
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

// Re-export unused helper types for tests/consumers.
pub use commands::CommandAction;
pub use context::{ContextComposer, ContextMessage as WindowMessage};
pub use llm::ToolCall as ModelToolCall;
pub use memory::{MemoryHit, MemoryRanker};
pub use storage::repo::Message as StoredMessage;
pub use tools::catalog::{Exposure, ToolDef};
pub use tools::ToolResult;

#[allow(dead_code)]
fn _unused(_: ContextMessage, _: ToolCall, _: CompactionCheckpoint) {}
