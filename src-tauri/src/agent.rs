//! Agent loop and compaction checkpoint — ported from `Core/Agent/AgentLoop.swift`
//! and `Core/Agent/CompactionService.swift`. Events are the UI contract: same names
//! and order as the Swift build.

use crate::context::{catalog_tokens, json_tokens, tokens_in, ToolSchema};
use crate::llm::{ProviderClient, ProviderError, ProviderEvent, ProviderMessage, Role, ToolCall};
use crate::safety::{irreversible_refusal, LoopGuard, NoAttemptGuard, RepetitionGuard, UntrustedContent};
use crate::storage::repo::Provider;
use crate::storage::Storage;
use crate::tools::{ToolRegistry, ToolResult};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub const MAX_STEPS: usize = 300;
pub const RUN_OUTPUT_BUDGET: usize = 160_000;
pub const TOOL_ERROR_PREFIX: &str = "ОШИБКА: ";
pub const RUN_OUTPUT_STUB: &str = "[вывод этого вызова не помещается в бюджет прогона]";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AgentEvent {
    StepStarted { step: usize },
    Delta { text: String },
    Reasoning { text: String },
    ToolStarted { name: String, summary: String },
    ToolFinished {
        call_id: String,
        name: String,
        arguments: String,
        summary: String,
        output: String,
        is_error: bool,
        image_path: Option<String>,
    },
    Usage { prompt_tokens: i64, completion_tokens: i64, cache_hit: i64, cache_miss: i64 },
    Truncated { reason: String },
    Completed,
}

pub struct AgentLoop<'a> {
    pub provider: Provider,
    pub model: String,
    pub registry: &'a mut ToolRegistry,
    pub storage: &'a mut Storage,
    pub client: ProviderClient,
    pub max_steps: Option<usize>,
    pub run_output_budget: usize,
    pub cache_key: Option<String>,
    /// Shared with the UI Stop button: false aborts the HTTP stream, retries, the
    /// agent loop and the currently awaited tool.
    pub running: Option<Arc<AtomicBool>>,
}

impl<'a> AgentLoop<'a> {
    pub fn new(
        provider: Provider,
        model: &str,
        registry: &'a mut ToolRegistry,
        storage: &'a mut Storage,
    ) -> Self {
        Self {
            provider,
            model: model.into(),
            registry,
            storage,
            client: ProviderClient::default(),
            max_steps: Some(MAX_STEPS),
            run_output_budget: RUN_OUTPUT_BUDGET,
            cache_key: None,
            running: None,
        }
    }

    fn is_aborted(&self) -> bool {
        self.running.as_ref().map(|flag| !flag.load(Ordering::SeqCst)).unwrap_or(false)
    }

    pub fn estimate_tokens(messages: &[ProviderMessage], schemas: &[ToolSchema]) -> usize {
        let mut total = 0usize;
        for message in messages {
            match message.role {
                Role::Tool => total += crate::context::tool_result_tokens(&message.content, "call_01234567"),
                _ => {
                    total += json_tokens(&message.content);
                    for call in &message.tool_calls {
                        total += crate::context::tool_call_tokens(&call.name, &call.arguments, &call.id);
                    }
                }
            }
        }
        total + catalog_tokens(schemas)
    }

    pub fn is_truncation(reason: &str) -> bool {
        ["length", "max_tokens", "content_filter"].contains(&reason.to_lowercase().as_str())
    }

    pub fn tool_content(result: &ToolResult) -> String {
        let text: String = result.output.chars().take(30_000).collect();
        if result.is_error { format!("{TOOL_ERROR_PREFIX}{text}") } else { text }
    }

    pub fn fit_tool_content(content: &str, remaining: usize) -> String {
        if remaining == 0 { return RUN_OUTPUT_STUB.into(); }
        let count = content.chars().count();
        if count <= remaining { return content.into(); }
        let marker = "\n[обрезано: бюджет прогона]";
        let keep = remaining.saturating_sub(marker.chars().count());
        format!("{}{}", content.chars().take(keep).collect::<String>(), marker)
    }

    pub fn guarded_tool_content(content: &str, tool: &str, is_error: bool) -> String {
        if is_error || UntrustedContent::is_untrusted(tool) {
            let source = if is_error { format!("{tool} error") } else { tool.to_string() };
            UntrustedContent::wrap(content, &source)
        } else { content.to_string() }
    }

    pub async fn run<F>(&mut self, history: Vec<ProviderMessage>, mut emit: F) -> Result<(), ProviderError>
    where
        F: FnMut(AgentEvent),
    {
        let all_schemas = self.registry.schemas();
        let can_use_tools = self.provider.capabilities_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .and_then(|value| value.get(&self.model).and_then(|caps| caps.get("tools")).and_then(|tools| tools.as_bool()))
            .unwrap_or(true);
        let schemas = if can_use_tools { &all_schemas[..] } else { &[] };
        let request_text = history
            .iter()
            .rev()
            .find(|message| message.role == Role::User)
            .map(|message| message.content.clone());
        let mut messages = history;
        let mut step = 0usize;
        let mut guard = LoopGuard::new(8, 24, 5, 20);
        let mut run_output_chars = 0usize;
        let mut saw_todo = false;
        let mut calls_since_todo_update = 0usize;
        let mut corrected = false;
        let mut tool_calls_in_run = 0usize;

        loop {
            if self.is_aborted() {
                emit(AgentEvent::Completed);
                return Ok(());
            }
            emit(AgentEvent::StepStarted { step });
            let mut length_retry_used = false;

            let (streamed_text, calls, finish_reason, repetition_stopped) = loop {
                let mut attempt_text = String::new();
                let mut attempt_reasoning = String::new();
                let mut attempt_calls: Vec<ToolCall> = Vec::new();
                let mut attempt_finish: Option<String> = None;
                let mut attempt_error: Option<ProviderError> = None;
                let mut attempt_repetition = false;
                let mut last_text_check = 0usize;
                let mut last_reasoning_check = 0usize;
                let suppress_reasoning = length_retry_used;
                let result = self.client.stream_cancellable(
                    &self.provider, &self.model, &messages, schemas,
                    self.cache_key.as_deref(), self.running.clone(),
                    |event| match event {
                        ProviderEvent::Delta(text) => {
                            if attempt_repetition {
                                return;
                            }
                            attempt_text.push_str(&text);
                            emit(AgentEvent::Delta { text });
                            if attempt_text.len().saturating_sub(last_text_check) >= 250 {
                                last_text_check = attempt_text.len();
                                if RepetitionGuard::is_looping(&attempt_text) {
                                    attempt_repetition = true;
                                }
                            }
                        }
                        ProviderEvent::Reasoning(text) => {
                            if attempt_repetition {
                                return;
                            }
                            attempt_reasoning.push_str(&text);
                            if !suppress_reasoning {
                                emit(AgentEvent::Reasoning { text });
                            }
                            if attempt_reasoning.len().saturating_sub(last_reasoning_check) >= 400 {
                                last_reasoning_check = attempt_reasoning.len();
                                if RepetitionGuard::is_looping(&attempt_reasoning) {
                                    attempt_repetition = true;
                                }
                            }
                        }
                        ProviderEvent::ToolCall { id, name, arguments } => {
                            attempt_calls.push(ToolCall { id, name, arguments });
                        }
                        ProviderEvent::Usage { prompt_tokens, completion_tokens, cache_hit, cache_miss } => {
                            emit(AgentEvent::Usage { prompt_tokens, completion_tokens, cache_hit, cache_miss });
                        }
                        ProviderEvent::Finished(reason) => attempt_finish = Some(reason),
                    },
                ).await;
                if let Err(error) = result { attempt_error = Some(error); }
                if self.is_aborted() {
                    emit(AgentEvent::Completed);
                    return Ok(());
                }
                if let Some(error) = attempt_error {
                    return Err(error);
                }
                let reason_lower = attempt_finish.as_deref().unwrap_or("").to_lowercase();
                if !length_retry_used
                    && reason_lower == "length"
                    && attempt_text.trim().is_empty()
                    && !attempt_reasoning.is_empty()
                    && !attempt_repetition
                {
                    length_retry_used = true;
                    continue;
                }
                break (attempt_text, attempt_calls, attempt_finish, attempt_repetition);
            };

            if repetition_stopped {
                emit(AgentEvent::Completed);
                return Ok(());
            }
            if let Some(reason) = finish_reason.as_deref().filter(|reason| Self::is_truncation(reason)) {
                emit(AgentEvent::Truncated { reason: reason.to_string() });
                emit(AgentEvent::Completed);
                return Ok(());
            }
            if calls.is_empty() {
                if !corrected
                    && NoAttemptGuard::should_correct(
                        request_text.as_deref(),
                        tool_calls_in_run,
                        &streamed_text,
                    )
                {
                    corrected = true;
                    messages.push(ProviderMessage::new(
                        Role::System,
                        NoAttemptGuard::CORRECTIVE_MESSAGE,
                    ));
                    step += 1;
                    continue;
                }
                emit(AgentEvent::Completed);
                return Ok(());
            }
            tool_calls_in_run += calls.len();
            messages.push(ProviderMessage::assistant(streamed_text, calls.clone()));
            let mut outcomes: Vec<(String, bool, String)> = Vec::new();
            for call in &calls {
                emit(AgentEvent::ToolStarted {
                    name: call.name.clone(),
                    summary: summary_for_call(call),
                });
            }
            for call in &calls {
                if self.is_aborted() {
                    emit(AgentEvent::Completed);
                    return Ok(());
                }
                let call_summary = summary_for_call(call);
                if let Some(reason) = irreversible_refusal(&call.name, &call.arguments) {
                    let result = ToolResult::err(format!("ОТКАЗ: {reason}"));
                    outcomes.push((call.name.clone(), true, result.output.clone()));
                    emit(AgentEvent::ToolFinished {
                        call_id: call.id.clone(), name: call.name.clone(), arguments: call.arguments.clone(),
                        summary: call_summary, output: result.output.clone(),
                        is_error: true, image_path: None,
                    });
                    messages.push(ProviderMessage::tool(UntrustedContent::wrap(&result.output, "safety"), &call.id));
                    continue;
                }
                let running = self.running.clone();
                let Some(result) = crate::llm::wait_or_abort(
                    self.registry.execute(self.storage, call), &running
                ).await else {
                    emit(AgentEvent::Completed);
                    return Ok(());
                };
                if self.is_aborted() {
                    emit(AgentEvent::Completed);
                    return Ok(());
                }
                let raw = Self::tool_content(&result);
                let fitted = Self::fit_tool_content(&raw, self.run_output_budget.saturating_sub(run_output_chars));
                run_output_chars += fitted.chars().count();
                let guarded = Self::guarded_tool_content(&fitted, &call.name, result.is_error);
                outcomes.push((call.name.clone(), result.is_error, result.output.clone()));
                emit(AgentEvent::ToolFinished {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                    summary: call_summary,
                    output: result.output.clone(),
                    is_error: result.is_error,
                    image_path: image_path(&result.output),
                });
                messages.push(ProviderMessage::tool(guarded, &call.id));
            }
            if calls.iter().any(|call| call.name == "todowrite") {
                saw_todo = true;
                calls_since_todo_update = 0;
            } else {
                calls_since_todo_update += calls.len();
            }
            if saw_todo {
                let todos = crate::todos::TodoStore::load(self.storage);
                if let Some(nudge) = todos.nudge(calls_since_todo_update) {
                    messages.push(ProviderMessage::new(Role::System, nudge));
                    calls_since_todo_update = 0;
                }
            }
            let stuck = guard.record(
                LoopGuard::call_signature(&calls),
                LoopGuard::progress_signature(&outcomes),
            );
            if stuck {
                emit(AgentEvent::Delta {
                    text: "\n\n_Остановился: повторяю одни и те же вызовы и получаю тот же результат — дальше без изменений не продвинусь. Скажи, что поменять в подходе, и я продолжу с этого места._".into(),
                });
                emit(AgentEvent::Completed);
                return Ok(());
            }
            if let Some(max) = self.max_steps
                && step + 1 >= max {
                    emit(AgentEvent::Delta {
                        text: format!("\n\n_Дошёл до предохранителя в {max} шагов. Работа не завершена — напиши «продолжай», и я продолжу с этого места._"),
                    });
                    emit(AgentEvent::Completed);
                    return Ok(());
                }
            step += 1;
        }
    }
}

/// Human-readable one-line summary for a tool row in the UI. The raw arguments
/// stay available separately for the expanded row; this is what the person sees
/// first: an actual command, path, query or URL instead of just "bash bash".
/// Separates prose from consecutive agent steps (text → tool → text). Without this
/// the step fragments are glued together: "Проверяю доступность.Wi-Fi ...".
pub fn ensure_paragraph_break(text: &mut String) {
    if text.is_empty() || text.ends_with("\n\n") {
        return;
    }
    if text.ends_with('\n') {
        text.push('\n');
    } else {
        text.push_str("\n\n");
    }
}

/// Human-readable one-line summary for a tool row in the UI. The raw arguments
/// stay available separately for the expanded row; this is what the person sees
/// first: an actual command, path, query or URL instead of just "bash bash".
pub fn summary_for_call(call: &ToolCall) -> String {
    let args: serde_json::Value = serde_json::from_str(&call.arguments).unwrap_or(serde_json::Value::Null);
    let text = |key: &str| args.get(key).and_then(|value| value.as_str()).unwrap_or("").trim().to_string();
    let first_text = || {
        for key in ["command", "query", "path", "url", "source", "name", "title", "alias", "id", "message"] {
            let value = text(key);
            if !value.is_empty() { return value; }
        }
        String::new()
    };
    let value = match call.name.as_str() {
        "bash" => {
            let command = text("command").split_whitespace().collect::<Vec<_>>().join(" ");
            if command.is_empty() { "команда".into() } else { command }
        }
        "fs_read" | "fs_write" | "edit_file" | "apply_patch" | "doc_read" | "doc_write"
        | "image_read" | "ocr" | "fs_mkdir" | "file_versions" | "restore_version" | "watch" => text("path"),
        "fs_list" | "fs_tree" | "index_workspace" => {
            let path = text("path");
            if path.is_empty() { ".".into() } else { path }
        }
        "fs_glob" | "fs_grep" => {
            let pattern = text("pattern");
            let path = text("path");
            if !path.is_empty() { format!("{pattern} · {path}") } else { pattern }
        }
        "fs_copy" | "fs_move" => format!("{} → {}", text("from"), text("to")),
        "git_commit" => {
            let message = text("message");
            if message.is_empty() { "commit".into() } else { format!("commit: {message}") }
        }
        "git_stash" | "workspace" | "settings" | "files" | "apps" | "windows" | "display"
        | "power" | "network" | "launchd" | "observe" | "skill_learn" | "todowrite" => {
            let action = text("action");
            let target = first_text();
            if action.is_empty() { target } else if target.is_empty() || target == action { action } else { format!("{action}: {target}") }
        }
        "process" => {
            let action = text("action");
            let target = text("command");
            let target = if target.is_empty() { text("id") } else { target };
            if target.is_empty() { action } else { format!("{action}: {target}") }
        }
        "secret_get" | "secret_save" => text("alias"),
        "memory_add" => text("text"),
        "memory_feedback" => format!("{} · {}", text("id"), text("verdict")),
        "webfetch" => text("url"),
        "browser" => {
            let action = text("action");
            let url = text("url");
            if url.is_empty() { action } else { format!("{action}: {url}") }
        }
        "websearch" | "memory_search" | "secret_search" | "history_search" | "search_code" => text("query"),
        "schedule_add" => text("title"),
        "schedule_remove" => text("id"),
        "skill_read" | "skill_remove" | "skill_install" => {
            let source = text("source");
            if source.is_empty() { text("name") } else { source }
        }
        _ => first_text(),
    };
    let cleaned = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        let flat = call.arguments.split_whitespace().collect::<Vec<_>>().join(" ");
        if flat.is_empty() || flat == "{}" { call.name.clone() } else { flat.chars().take(160).collect() }
    } else {
        cleaned.chars().take(180).collect()
    }
}

fn image_path(output: &str) -> Option<String> {
    if let Some(start) = output.find("[image: ") {
        let rest = &output[start + "[image: ".len()..];
        if let Some(end) = rest.find(']') { return Some(rest[..end].trim().to_string()); }
    }
    output.find("Скриншот: ").map(|start| output[start + "Скриншот: ".len()..].trim().to_string())
        .filter(|path| path.ends_with(".png"))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompactionCheckpoint {
    pub summary: String,
    #[serde(rename = "covered")]
    pub covered: i64,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(default, rename = "summarized_up_to")]
    pub summarized_up_to: Option<i64>,
}

pub struct CompactionService;

impl CompactionService {
    pub const KEY: &'static str = "compaction.checkpoint";

    pub fn load_checkpoint(storage: &Storage) -> Result<Option<CompactionCheckpoint>, String> {
        let Some(raw) = storage.get_state(Self::KEY).map_err(|e| e.to_string())? else { return Ok(None) };
        Ok(serde_json::from_str(&raw).ok())
    }

    pub fn save_checkpoint(storage: &Storage, checkpoint: &CompactionCheckpoint) -> Result<(), String> {
        let raw = serde_json::to_string(checkpoint).map_err(|e| e.to_string())?;
        storage.set_state(Self::KEY, &raw).map_err(|e| e.to_string())?;
        if let Some(boundary) = checkpoint.summarized_up_to {
            storage.conn.execute(
                "INSERT INTO chat_state (id, summarized_up_to, covered_message_count, updated_at)
                 VALUES (1, ?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET
                    summarized_up_to = excluded.summarized_up_to,
                    covered_message_count = excluded.covered_message_count,
                    updated_at = excluded.updated_at",
                rusqlite::params![boundary, checkpoint.covered, checkpoint.created_at],
            ).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn load_summarized_up_to(storage: &Storage) -> Result<i64, String> {
        storage.conn.query_row("SELECT summarized_up_to FROM chat_state WHERE id = 1", [], |row| row.get(0))
            .map_err(|e| e.to_string())
    }

    pub fn summarizable(messages: &[crate::context::ContextMessage]) -> Vec<crate::context::ContextMessage> {
        messages.iter().filter(|message| {
            if message.role == "assistant" { !message.text.is_empty() || !message.extra.is_empty() } else { true }
        }).cloned().collect()
    }

    pub fn batches(messages: &[crate::context::ContextMessage], budget: usize) -> Vec<Vec<crate::context::ContextMessage>> {
        let mut result = Vec::new();
        let mut current = Vec::new();
        let mut used = 0usize;
        for message in messages {
            let cost = message.tokens.min(1_400) + 8;
            if !current.is_empty() && used + cost > budget {
                result.push(std::mem::take(&mut current));
                used = 0;
            }
            current.push(message.clone());
            used += cost;
        }
        if !current.is_empty() { result.push(current); }
        result
    }

    pub fn prompt_for_batch(previous: &str, messages: &[crate::context::ContextMessage]) -> String {
        let transcript = messages.iter().map(|message| {
            format!("[{}] {}: {}", message.id, message.role, message.text)
        }).collect::<Vec<_>>().join("\n");
        format!(
            "Ты сжимаешь историю разговора в фактическое саммари по семи разделам: цель, требования, решения, состояние, следующий шаг, важные файлы, контекст. Не выдумывай и не теряй решения.\n\nПредыдущее саммари:\n{previous}\n\nНовые сообщения:\n{transcript}"
        )
    }
}

pub fn prompt_tokens(text: &str) -> usize { tokens_in(text) }
