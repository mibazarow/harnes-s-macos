//! Agent loop and compaction checkpoint — ported from `Core/Agent/AgentLoop.swift`
//! and `Core/Agent/CompactionService.swift`. Events are the UI contract: same names
//! and order as the Swift build.

use crate::compaction::{
    apply_prefix_summary, estimate_messages_tokens, safe_prefix_cut, shake_tool_outputs,
    summarize_prefix, ShakeConfig,
};
use crate::context::{catalog_tokens, json_tokens, tokens_in, ContextComposer, ToolSchema};
use crate::llm::{ProviderClient, ProviderError, ProviderEvent, ProviderMessage, Role, ToolCall};
use crate::models::ModelChoice;
use crate::rules::{self, RuleMatch, RuleSet};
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
pub const STREAM_CONTINUE_MAX: usize = 3;
pub const STREAM_RETRY_MAX: usize = 4;
pub const EMPTY_RETRY_MAX: usize = 2;
pub const MAX_RULE_INTERRUPTS: usize = 3;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AgentEvent {
    StepStarted { step: usize },
    Delta { text: String },
    Reasoning { text: String },
    /// Rolls back the tail of the currently streamed attempt after a retry or a
    /// stream-rule interruption, so the next attempt is not duplicated in the UI.
    Retract { text_chars: usize, reasoning_chars: usize },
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
    Warning { text: String },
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
    /// Remaining provider/model fallbacks for this turn.
    pub fallback_candidates: Vec<ModelChoice>,
    /// Stream rules (TTSR) loaded from config and workspace.
    pub rules: RuleSet,
    /// Context window for mid-turn maintenance; 0 disables it.
    pub context_window: i64,
    pub compaction_threshold_percent: f64,
    /// Secondary model candidates used for summaries; empty means the active model.
    pub summary_candidates: Vec<ModelChoice>,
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
            fallback_candidates: Vec::new(),
            rules: RuleSet::default(),
            context_window: 0,
            compaction_threshold_percent: 85.0,
            summary_candidates: Vec::new(),
        }
    }

    fn is_aborted(&self) -> bool {
        self.running.as_ref().map(|flag| !flag.load(Ordering::SeqCst)).unwrap_or(false)
    }

    fn summary_choices(&self) -> Vec<ModelChoice> {
        if !self.summary_candidates.is_empty() {
            return self.summary_candidates.clone();
        }
        vec![ModelChoice { provider: self.provider.clone(), model: self.model.clone() }]
    }

    fn take_fallback(&mut self) -> Option<ModelChoice> {
        if self.fallback_candidates.is_empty() {
            return None;
        }
        let next = self.fallback_candidates.remove(0);
        self.provider = next.provider.clone();
        self.model = next.model.clone();
        self.context_window = next.provider.context_window;
        Some(next)
    }

    async fn maintain_context<F>(
        &mut self,
        messages: &mut Vec<ProviderMessage>,
        schemas: &[ToolSchema],
        emit: &mut F,
    ) where
        F: FnMut(AgentEvent),
    {
        if self.context_window <= 0 || messages.len() <= 2 {
            return;
        }
        let budget = ContextComposer::default()
            .budget(self.context_window, self.compaction_threshold_percent);
        let threshold = budget.threshold_tokens.max(1) as usize;
        let mut tokens = estimate_messages_tokens(messages, schemas);
        if tokens <= threshold {
            return;
        }
        let mut changed = false;
        let shaked = shake_tool_outputs(
            messages,
            self.storage,
            &self.registry.data_dir,
            &self.registry.workspace,
            &ShakeConfig::default(),
        );
        if shaked.pruned > 0 {
            changed = true;
            tokens = estimate_messages_tokens(messages, schemas);
        }
        if tokens > threshold {
            let keep_tokens = ((budget.target_tokens.max(2_000) as usize) * 45 / 100).max(1_000);
            let cut = safe_prefix_cut(messages, keep_tokens);
            if cut > 1 && cut < messages.len() {
                let prefix = messages[1..cut].to_vec();
                let choices = self.summary_choices();
                let client = crate::models::background_client();
                match summarize_prefix(&client, &choices, &prefix, "", self.running.clone()).await {
                    Ok(summary) => {
                        let before_prefix: usize = prefix
                            .iter()
                            .filter(|message| message.role != Role::System)
                            .map(crate::compaction::message_tokens)
                            .sum();
                        let summary_tokens = tokens_in(&format!(
                            "[Сводка предыдущей части работы]\n{summary}\n[/Сводка]"
                        ));
                        if summary_tokens < before_prefix {
                            apply_prefix_summary(messages, cut, &summary);
                            changed = true;
                            tokens = estimate_messages_tokens(messages, schemas);
                        }
                    }
                    Err(error) => eprintln!("compaction: {error}"),
                }
            }
        }
        // Last-resort guard: never let an oversized context hit the provider.
        let usable = budget.usable.max(1) as usize;
        if tokens > usable && messages.len() > 2 {
            let mut guard = 0usize;
            while estimate_messages_tokens(messages, schemas) > usable && messages.len() > 2 && guard < 64 {
                guard += 1;
                let summary_kept = messages.get(1).map(|message| {
                    message.role == Role::User
                        && message.content.starts_with("[Сводка предыдущей части работы]")
                }).unwrap_or(false);
                let first_drop = if summary_kept { 2 } else { 1 };
                if first_drop >= messages.len() - 1 {
                    break;
                }
                let mut drop_end = first_drop + 1;
                if messages[first_drop].role == Role::Assistant && !messages[first_drop].tool_calls.is_empty() {
                    while drop_end < messages.len() && messages[drop_end].role == Role::Tool {
                        drop_end += 1;
                    }
                }
                if drop_end >= messages.len() {
                    break;
                }
                messages.drain(first_drop..drop_end);
                changed = true;
            }
            tokens = estimate_messages_tokens(messages, schemas);
        }
        if changed {
            emit(AgentEvent::Warning {
                text: format!("История сжата, чтобы поместиться в окно (≈{tokens} токенов)."),
            });
        }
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
        let mut rules = std::mem::take(&mut self.rules);

        loop {
            if self.is_aborted() {
                emit(AgentEvent::Completed);
                return Ok(());
            }
            self.maintain_context(&mut messages, schemas, &mut emit).await;
            emit(AgentEvent::StepStarted { step });
            rules.set_step(step);
            let mut length_retry_used = false;
            let mut empty_retries = 0usize;
            let mut turn_retries = 0usize;
            let mut continuation_attempts = 0usize;
            let mut rule_interrupts = 0usize;
            let mut prior_text = String::new();
            let mut prior_reasoning = String::new();
            let mut step_reminders: Vec<String> = Vec::new();

            let (streamed_text, final_attempt_text, calls, finish_reason, repetition_stopped) = loop {
                let suppress_reasoning = length_retry_used;
                let mut attempt_text = String::new();
                let mut attempt_reasoning = String::new();
                let mut attempt_calls: Vec<ToolCall> = Vec::new();
                let mut attempt_finish: Option<String> = None;
                let mut attempt_repetition = false;
                let mut attempt_rule: Option<RuleMatch> = None;
                let mut last_text_check = 0usize;
                let mut last_reasoning_check = 0usize;
                let local_stop = Arc::new(AtomicBool::new(false));
                let rules_active = rule_interrupts < MAX_RULE_INTERRUPTS;
                let local_stop_cb = local_stop.clone();
                let result = self.client.stream_cancellable_ex(
                    &self.provider, &self.model, &messages, schemas,
                    self.cache_key.as_deref(), self.running.clone(), Some(local_stop.clone()),
                    |event| match event {
                        ProviderEvent::Delta(text) => {
                            if attempt_repetition || attempt_rule.is_some() {
                                return;
                            }
                            attempt_text.push_str(&text);
                            emit(AgentEvent::Delta { text: text.clone() });
                            if attempt_text.len().saturating_sub(last_text_check) >= 80 {
                                last_text_check = attempt_text.len();
                                if RepetitionGuard::is_looping(&attempt_text) {
                                    attempt_repetition = true;
                                } else if rules_active
                                    && let Some(found) = rules.check_text(&attempt_text)
                                {
                                    attempt_rule = Some(found);
                                    local_stop_cb.store(true, Ordering::SeqCst);
                                }
                            }
                        }
                        ProviderEvent::Reasoning(text) => {
                            if attempt_repetition || attempt_rule.is_some() {
                                return;
                            }
                            attempt_reasoning.push_str(&text);
                            if !suppress_reasoning {
                                emit(AgentEvent::Reasoning { text: text.clone() });
                            }
                            if attempt_reasoning.len().saturating_sub(last_reasoning_check) >= 120 {
                                last_reasoning_check = attempt_reasoning.len();
                                if RepetitionGuard::is_looping(&attempt_reasoning) {
                                    attempt_repetition = true;
                                } else if rules_active
                                    && let Some(found) = rules.check_thinking(&attempt_reasoning)
                                {
                                    attempt_rule = Some(found);
                                    local_stop_cb.store(true, Ordering::SeqCst);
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
                if self.is_aborted() {
                    emit(AgentEvent::Completed);
                    return Ok(());
                }
                if local_stop.load(Ordering::SeqCst)
                    && let Some(found) = attempt_rule.take()
                {
                    let text_chars = attempt_text.chars().count();
                    let reasoning_chars = if suppress_reasoning { 0 } else { attempt_reasoning.chars().count() };
                    if text_chars > 0 || reasoning_chars > 0 {
                        emit(AgentEvent::Retract { text_chars, reasoning_chars });
                    }
                    messages.push(ProviderMessage::new(Role::System, rules::interrupt_notice(&found)));
                    rule_interrupts += 1;
                    continue;
                }
                if let Err(error) = result {
                    let committed_text = !attempt_text.trim().is_empty();
                    let retryable = error.is_retryable();
                    if retryable && committed_text && continuation_attempts < STREAM_CONTINUE_MAX {
                        continuation_attempts += 1;
                        let partial_text = std::mem::take(&mut attempt_text);
                        let partial_reasoning = std::mem::take(&mut attempt_reasoning);
                        prior_text.push_str(&partial_text);
                        prior_reasoning.push_str(&partial_reasoning);
                        messages.push(ProviderMessage::assistant(partial_text, vec![]));
                        messages.push(ProviderMessage::new(
                            Role::System,
                            stream_continue_notice(continuation_attempts, STREAM_CONTINUE_MAX),
                        ));
                        turn_retries = 0;
                        empty_retries = 0;
                        let delay = self.client.delay_for_attempt(continuation_attempts, error.retry_after());
                        if crate::llm::wait_or_abort(tokio::time::sleep(delay), &self.running).await.is_none() {
                            emit(AgentEvent::Completed);
                            return Ok(());
                        }
                        continue;
                    }
                    if retryable
                        && !committed_text
                        && turn_retries < STREAM_RETRY_MAX
                        && self.fallback_candidates.is_empty()
                    {
                        turn_retries += 1;
                        let text_chars = attempt_text.chars().count();
                        let reasoning_chars = if suppress_reasoning { 0 } else { attempt_reasoning.chars().count() };
                        if text_chars > 0 || reasoning_chars > 0 {
                            emit(AgentEvent::Retract { text_chars, reasoning_chars });
                        }
                        let delay = self.client.delay_for_attempt(turn_retries, error.retry_after());
                        if crate::llm::wait_or_abort(tokio::time::sleep(delay), &self.running).await.is_none() {
                            emit(AgentEvent::Completed);
                            return Ok(());
                        }
                        continue;
                    }
                    if let Some(next) = self.take_fallback() {
                        eprintln!("agent: ошибка провайдера ({error}), переключаюсь на {}", next.label());
                        if committed_text {
                            continuation_attempts += 1;
                            let partial_text = std::mem::take(&mut attempt_text);
                            let partial_reasoning = std::mem::take(&mut attempt_reasoning);
                            prior_text.push_str(&partial_text);
                            prior_reasoning.push_str(&partial_reasoning);
                            messages.push(ProviderMessage::assistant(partial_text, vec![]));
                            messages.push(ProviderMessage::new(
                                Role::System,
                                stream_continue_notice(continuation_attempts, STREAM_CONTINUE_MAX),
                            ));
                        } else {
                            let text_chars = attempt_text.chars().count();
                            let reasoning_chars = if suppress_reasoning { 0 } else { attempt_reasoning.chars().count() };
                            if text_chars > 0 || reasoning_chars > 0 {
                                emit(AgentEvent::Retract { text_chars, reasoning_chars });
                            }
                        }
                        turn_retries = 0;
                        empty_retries = 0;
                        continue;
                    }
                    if committed_text {
                        emit(AgentEvent::Truncated { reason: "stream_interrupted".into() });
                        emit(AgentEvent::Completed);
                        return Ok(());
                    }
                    return Err(error);
                }
                if attempt_repetition {
                    emit(AgentEvent::Completed);
                    return Ok(());
                }
                // Final check for rules whose condition only matched at the end.
                if let Some(found) = rules.check_text(&attempt_text)
                    .or_else(|| rules.check_thinking(&attempt_reasoning))
                {
                    if found.interrupt && rule_interrupts < MAX_RULE_INTERRUPTS {
                        let text_chars = attempt_text.chars().count();
                        let reasoning_chars = if suppress_reasoning { 0 } else { attempt_reasoning.chars().count() };
                        if text_chars > 0 || reasoning_chars > 0 {
                            emit(AgentEvent::Retract { text_chars, reasoning_chars });
                        }
                        messages.push(ProviderMessage::new(Role::System, rules::interrupt_notice(&found)));
                        rule_interrupts += 1;
                        continue;
                    }
                    if !found.interrupt {
                        step_reminders.push(rules::reminder_notice(&found));
                    }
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
                let nothing = attempt_text.trim().is_empty()
                    && attempt_reasoning.trim().is_empty()
                    && attempt_calls.is_empty();
                if nothing
                    && empty_retries < EMPTY_RETRY_MAX
                    && (attempt_finish.is_none() || reason_lower == "stop" || reason_lower.is_empty())
                {
                    empty_retries += 1;
                    let delay = self.client.delay_for_attempt(empty_retries, None);
                    if !delay.is_zero()
                        && crate::llm::wait_or_abort(tokio::time::sleep(delay), &self.running).await.is_none()
                    {
                        emit(AgentEvent::Completed);
                        return Ok(());
                    }
                    continue;
                }
                let mut interrupt_rule: Option<RuleMatch> = None;
                let mut tool_reminders: Vec<String> = Vec::new();
                for call in &attempt_calls {
                    if let Some(found) = rules.check_tool(call) {
                        if found.interrupt && rule_interrupts < MAX_RULE_INTERRUPTS {
                            if interrupt_rule.is_none() {
                                interrupt_rule = Some(found);
                            }
                        } else if !found.interrupt {
                            tool_reminders.push(rules::reminder_notice(&found));
                        }
                    }
                }
                if let Some(found) = interrupt_rule {
                    let text_chars = attempt_text.chars().count();
                    let reasoning_chars = if suppress_reasoning { 0 } else { attempt_reasoning.chars().count() };
                    if text_chars > 0 || reasoning_chars > 0 {
                        emit(AgentEvent::Retract { text_chars, reasoning_chars });
                    }
                    messages.push(ProviderMessage::new(Role::System, rules::interrupt_notice(&found)));
                    rule_interrupts += 1;
                    continue;
                }
                rules::dedup_notices(&mut tool_reminders);
                step_reminders.extend(tool_reminders);
                let combined_text = format!("{prior_text}{attempt_text}");
                let combined_reasoning = format!("{prior_reasoning}{attempt_reasoning}");
                let _ = combined_reasoning;
                break (
                    combined_text,
                    attempt_text,
                    attempt_calls,
                    attempt_finish,
                    attempt_repetition,
                );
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
            messages.push(ProviderMessage::assistant(final_attempt_text, calls.clone()));
            let mut outcomes: Vec<(String, bool, String)> = Vec::new();
            let mut todo_update_failed = false;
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
                if call.name == "todowrite" && result.is_error {
                    todo_update_failed = true;
                }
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
            // Trusted rule reminders collected for these tool calls.
            for reminder in step_reminders.drain(..) {
                messages.push(ProviderMessage::new(Role::System, reminder));
            }
            if todo_update_failed {
                messages.push(ProviderMessage::new(
                    Role::System,
                    "Обновление плана не применилось: ошибка инструмента. Прогресс не виден пользователю — исправь вызов todowrite и повтори.",
                ));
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

fn stream_continue_notice(attempt: usize, max: usize) -> String {
    format!(
        "<system-injection>\nСоединение с провайдером оборвалось посреди ответа: твой последний ход обрезан после текста выше, который пользователь уже видел. Продолжи ровно с места остановки. Не повторяй, не пересказывай и не начинай заново уже написанное.\nПопытка продолжения {attempt}/{max}.\n</system-injection>"
    )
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
