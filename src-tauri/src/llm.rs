//! Provider HTTP + SSE client ported from `Core/LLM/ProviderClient.swift`.
//! Same request fields, retries before the first byte, one retry without sampling
//! penalties on a generic invalid_request, and no cache fields for cloud endpoints.

use crate::context::ToolSchema;
use crate::storage::repo::Provider;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Role {
    #[serde(rename = "system")]
    System,
    #[serde(rename = "user")]
    User,
    #[serde(rename = "assistant")]
    Assistant,
    #[serde(rename = "tool")]
    Tool,
}

impl Role {
    pub fn as_str(&self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderMessage {
    pub role: Role,
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub tool_call_id: Option<String>,
    pub images: Vec<Vec<u8>>,
}

impl ProviderMessage {
    pub fn new(role: Role, content: impl Into<String>) -> Self {
        Self { role, content: content.into(), tool_calls: vec![], tool_call_id: None, images: vec![] }
    }
    pub fn tool(content: impl Into<String>, call_id: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_calls: vec![],
            tool_call_id: Some(call_id.into()),
            images: vec![],
        }
    }
    pub fn assistant(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self { role: Role::Assistant, content: content.into(), tool_calls, tool_call_id: None, images: vec![] }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningLevel {
    Off,
    Minimal,
    Medium,
    Maximum,
}

impl ReasoningLevel {
    pub fn parse(raw: &str) -> Self {
        match raw {
            "minimal" => ReasoningLevel::Minimal,
            "medium" => ReasoningLevel::Medium,
            "maximum" => ReasoningLevel::Maximum,
            _ => ReasoningLevel::Off,
        }
    }
    pub fn api_value(&self) -> &'static str {
        match self {
            ReasoningLevel::Off => "off",
            ReasoningLevel::Minimal => "low",
            ReasoningLevel::Medium => "medium",
            ReasoningLevel::Maximum => "high",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SamplingOptions {
    pub temperature: f64,
    pub presence_penalty: Option<f64>,
    pub frequency_penalty: Option<f64>,
    pub max_tokens: Option<i64>,
}

impl SamplingOptions {
    pub fn full(temperature: f64, max_tokens: Option<i64>) -> Self {
        Self {
            temperature,
            presence_penalty: Some(0.2),
            frequency_penalty: Some(0.15),
            max_tokens,
        }
    }
    pub fn minimal(&self) -> Self {
        Self {
            temperature: self.temperature,
            presence_penalty: None,
            frequency_penalty: None,
            max_tokens: self.max_tokens,
        }
    }
    pub fn payload(&self) -> serde_json::Value {
        let mut payload = serde_json::Map::new();
        payload.insert("temperature".into(), serde_json::json!(self.temperature));
        if let Some(value) = self.presence_penalty {
            payload.insert("presence_penalty".into(), serde_json::json!(value));
        }
        if let Some(value) = self.frequency_penalty {
            payload.insert("frequency_penalty".into(), serde_json::json!(value));
        }
        if let Some(value) = self.max_tokens {
            payload.insert("max_tokens".into(), serde_json::json!(value));
        }
        serde_json::Value::Object(payload)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ProviderEvent {
    Delta(String),
    Reasoning(String),
    ToolCall { id: String, name: String, arguments: String },
    Usage { prompt_tokens: i64, completion_tokens: i64, cache_hit: i64, cache_miss: i64 },
    Finished(String),
}

#[derive(Debug, Clone)]
pub enum ProviderError {
    BadUrl(String),
    Http { status: u16, body: String, retry_after: Option<f64> },
    EmptyResponse,
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProviderError::BadUrl(value) => write!(f, "Некорректный Base URL: {value}"),
            ProviderError::Http { status, body, .. } if body.is_empty() => write!(f, "Провайдер вернул HTTP {status}."),
            ProviderError::Http { status, body, .. } => write!(f, "HTTP {status}: {body}"),
            ProviderError::EmptyResponse => write!(f, "Провайдер вернул пустой ответ."),
        }
    }
}
impl std::error::Error for ProviderError {}

impl ProviderError {
    pub fn is_context_overflow(&self) -> bool {
        let ProviderError::Http { status, body, .. } = self else { return false };
        if ![400, 413, 422].contains(status) { return false; }
        let text = body.to_lowercase();
        [
            "context length", "context_length", "context window", "maximum context",
            "prompt is too long", "too many tokens", "input is too long", "exceeds the maximum",
            "request too large", "reduce the length", "maximum number of tokens",
            "tokens exceed", "context overflow",
        ].iter().any(|marker| text.contains(marker))
    }

    /// Transient transport/provider failures that are safe to retry before any
    /// visible output has been committed. Context overflow is handled separately.
    pub fn is_retryable(&self) -> bool {
        if self.is_context_overflow() { return false; }
        match self {
            ProviderError::EmptyResponse => true,
            ProviderError::BadUrl(_) => false,
            ProviderError::Http { status, body, .. } => {
                if *status == 0 {
                    return true;
                }
                if is_transient(*status) {
                    return true;
                }
                if *status == 400 || *status == 422 {
                    let text = body.to_lowercase();
                    return [
                        "overloaded", "rate limit", "too many requests", "try again",
                        "retry your request", "temporarily", "stream_incomplete",
                        "connection reset", "connection closed", "timeout", "timed out",
                    ]
                    .iter()
                    .any(|marker| text.contains(marker));
                }
                false
            }
        }
    }

    pub fn retry_after(&self) -> Option<f64> {
        match self {
            ProviderError::Http { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<f64> {
    let value = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<f64>() {
        return Some(seconds.max(0.0));
    }
    None
}

pub fn chat_url(base_url: &str) -> Option<String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() { return None; }
    if trimmed.ends_with("/chat/completions") {
        Some(trimmed.to_string())
    } else {
        Some(format!("{trimmed}/chat/completions"))
    }
}

pub fn is_local(base_url: &str) -> bool {
    let Some(host) = url_host(base_url) else { return false };
    if host == "localhost" || host == "127.0.0.1" || host == "::1" || host.ends_with(".local") {
        return true;
    }
    let parts: Vec<u8> = host.split('.').filter_map(|part| part.parse().ok()).collect();
    if parts.len() != 4 { return false; }
    parts[0] == 10 || parts[0] == 127
        || (parts[0] == 192 && parts[1] == 168)
        || (parts[0] == 172 && (16..=31).contains(&parts[1]))
}

fn url_host(base_url: &str) -> Option<String> {
    let after = base_url.split("://").nth(1)?;
    let authority = after.split('/').next()?;
    Some(authority.rsplit('@').next()?.split(':').next()?.to_lowercase())
}

pub fn encode_message(message: &ProviderMessage) -> serde_json::Value {
    let mut object = serde_json::Map::new();
    object.insert("role".into(), serde_json::json!(message.role.as_str()));
    if message.images.is_empty() {
        object.insert("content".into(), serde_json::json!(message.content));
    } else {
        use base64::Engine as _;
        let mut parts = Vec::new();
        if !message.content.is_empty() {
            parts.push(serde_json::json!({"type": "text", "text": message.content}));
        }
        for image in &message.images {
            let mime = if image.starts_with(&[0x89, b'P', b'N', b'G']) {
                "image/png"
            } else if image.starts_with(&[0x47, 0x49, 0x46]) {
                "image/gif"
            } else if image.starts_with(&[0x52, 0x49, 0x46, 0x46]) {
                "image/webp"
            } else if image.starts_with(&[0x42, 0x4D]) {
                "image/bmp"
            } else {
                "image/jpeg"
            };
            let encoded = base64::engine::general_purpose::STANDARD.encode(image);
            parts.push(serde_json::json!({
                "type": "image_url",
                "image_url": {"url": format!("data:{mime};base64,{encoded}")}
            }));
        }
        object.insert("content".into(), serde_json::Value::Array(parts));
    }
    if !message.tool_calls.is_empty() {
        let calls: Vec<_> = message.tool_calls.iter().map(|call| serde_json::json!({
            "id": call.id, "type": "function",
            "function": {"name": call.name, "arguments": call.arguments}
        })).collect();
        object.insert("tool_calls".into(), serde_json::Value::Array(calls));
    }
    if let Some(id) = &message.tool_call_id {
        object.insert("tool_call_id".into(), serde_json::json!(id));
    }
    serde_json::Value::Object(object)
}

pub fn encode_request(
    model: &str,
    messages: &[ProviderMessage],
    reasoning: ReasoningLevel,
    tools: &[ToolSchema],
    sampling: &SamplingOptions,
    cache_key: Option<&str>,
    cache_fields: bool,
) -> serde_json::Value {
    let mut payload = serde_json::Map::new();
    payload.insert("model".into(), serde_json::json!(model));
    payload.insert("stream".into(), serde_json::json!(true));
    payload.insert("temperature".into(), serde_json::json!(sampling.temperature));
    payload.insert(
        "messages".into(),
        serde_json::Value::Array(messages.iter().map(encode_message).collect()),
    );
    if cache_fields {
        payload.insert("cache_prompt".into(), serde_json::json!(true));
        if let Some(key) = cache_key {
            payload.insert("prompt_cache_key".into(), serde_json::json!(key));
        }
    }
    if let Some(value) = sampling.presence_penalty {
        payload.insert("presence_penalty".into(), serde_json::json!(value));
    }
    if let Some(value) = sampling.frequency_penalty {
        payload.insert("frequency_penalty".into(), serde_json::json!(value));
    }
    if let Some(value) = sampling.max_tokens {
        payload.insert("max_tokens".into(), serde_json::json!(value));
    }
    if reasoning != ReasoningLevel::Off {
        payload.insert("reasoning_effort".into(), serde_json::json!(reasoning.api_value()));
    }
    if !tools.is_empty() {
        let schemas: Vec<_> = tools.iter().map(|tool| serde_json::json!({
            "type": "function",
            "function": {
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters
            }
        })).collect();
        payload.insert("tools".into(), serde_json::Value::Array(schemas));
        payload.insert("tool_choice".into(), serde_json::json!("auto"));
    }
    serde_json::Value::Object(payload)
}

pub fn rejects_sampling_fields(body: &str) -> bool {
    let text = body.to_lowercase();
    [
        "presence_penalty", "frequency_penalty", "max_tokens",
        "unrecognized", "unknown parameter", "unsupported parameter",
        "not supported", "extra fields not permitted", "invalid parameter",
        "invalid_request", "invalid request", "bad request", "некорректный запрос",
    ].iter().any(|marker| text.contains(marker))
}

pub const DEFAULT_MAX_RETRIES: usize = 10;
pub const MAX_BACKOFF_MS: f64 = 8_000.0;
pub const DEFAULT_MAX_DELAY_MS: f64 = 300_000.0;

#[derive(Debug, Clone)]
pub struct ProviderClient {
    /// Explicit legacy/custom delay list. Empty means the exponential policy below.
    pub retry_delays: Vec<f64>,
    pub max_retries: usize,
    pub base_delay_ms: f64,
    pub max_delay_ms: f64,
    http: reqwest::Client,
}

impl Default for ProviderClient {
    fn default() -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(300))
            .build()
            .expect("http client");
        Self {
            retry_delays: Vec::new(),
            max_retries: DEFAULT_MAX_RETRIES,
            base_delay_ms: 500.0,
            max_delay_ms: DEFAULT_MAX_DELAY_MS,
            http,
        }
    }
}

impl ProviderClient {
    /// Fixed delays list; an empty list disables automatic transient retries.
    pub fn with_retries(retry_delays: Vec<f64>) -> Self {
        Self {
            max_retries: retry_delays.len(),
            retry_delays,
            base_delay_ms: 0.0,
            ..Self::default()
        }
    }

    pub fn with_policy(max_retries: usize, base_delay_ms: f64, max_delay_ms: f64) -> Self {
        Self {
            retry_delays: Vec::new(),
            max_retries,
            base_delay_ms,
            max_delay_ms,
            ..Self::default()
        }
    }

    /// Exponential backoff with 75–100% jitter, capped at 8s per retry; a
    /// provider `Retry-After` wins and is bounded by `max_delay_ms`.
    pub fn delay_for_attempt(&self, attempt: usize, retry_after: Option<f64>) -> Duration {
        if let Some(seconds) = retry_after {
            let capped = seconds.clamp(0.0, self.max_delay_ms / 1000.0);
            return Duration::from_secs_f64(capped);
        }
        if !self.retry_delays.is_empty() {
            let index = attempt.saturating_sub(1).min(self.retry_delays.len() - 1);
            return Duration::from_secs_f64(self.retry_delays[index].clamp(0.0, 30.0));
        }
        if self.base_delay_ms <= 0.0 {
            return Duration::ZERO;
        }
        let exponent = attempt.saturating_sub(1).min(16) as i32;
        let capped = (self.base_delay_ms * 2f64.powi(exponent)).min(MAX_BACKOFF_MS);
        let delay = capped * jitter_factor() / 1000.0;
        Duration::from_secs_f64(delay.min(self.max_delay_ms / 1000.0).max(0.0))
    }

    /// Streams one model answer. `emit` receives events in order; the return value is
    /// the provider finish reason when present.
    pub async fn stream<F>(
        &self,
        provider: &Provider,
        model: &str,
        messages: &[ProviderMessage],
        tools: &[ToolSchema],
        cache_key: Option<&str>,
        emit: F,
    ) -> Result<Option<String>, ProviderError>
    where
        F: FnMut(ProviderEvent),
    {
        self.stream_cancellable(provider, model, messages, tools, cache_key, None, emit).await
    }

    /// Same as `stream`, but stops promptly when `running` becomes `false`: the
    /// in-flight HTTP request, retry sleep and SSE reader are all dropped. `Ok(None)`
    /// with a cleared flag means "cancelled by the person", not "finished".
    #[allow(clippy::too_many_arguments)]
    pub async fn stream_cancellable<F>(
        &self,
        provider: &Provider,
        model: &str,
        messages: &[ProviderMessage],
        tools: &[ToolSchema],
        cache_key: Option<&str>,
        running: Option<Arc<AtomicBool>>,
        emit: F,
    ) -> Result<Option<String>, ProviderError>
    where
        F: FnMut(ProviderEvent),
    {
        self.stream_cancellable_ex(provider, model, messages, tools, cache_key, running, None, emit).await
    }

    /// Like `stream_cancellable`, with an optional per-attempt stop flag whose
    /// raised state cancels the in-flight request. `Ok(None)` means cancelled;
    /// callers check which flag was set.
    #[allow(clippy::too_many_arguments)]
    pub async fn stream_cancellable_ex<F>(
        &self,
        provider: &Provider,
        model: &str,
        messages: &[ProviderMessage],
        tools: &[ToolSchema],
        cache_key: Option<&str>,
        running: Option<Arc<AtomicBool>>,
        local_stop: Option<Arc<AtomicBool>>,
        mut emit: F,
    ) -> Result<Option<String>, ProviderError>
    where
        F: FnMut(ProviderEvent),
    {
        let url = chat_url(&provider.base_url).ok_or_else(|| ProviderError::BadUrl(provider.base_url.clone()))?;
        let local = is_local(&provider.base_url);
        let ceiling = if ReasoningLevel::parse(&provider.reasoning_level) == ReasoningLevel::Off {
            8_192
        } else {
            32_768
        };
        let full = SamplingOptions::full(provider.temperature, Some(ceiling));
        let mut options = full.clone();
        let mut retries = 0usize;

        'request: loop {
            if aborted_flags(&running, &local_stop) {
                return Ok(None);
            }
            let body = encode_request(
                model, messages, ReasoningLevel::parse(&provider.reasoning_level), tools,
                &options, cache_key.filter(|_| local), local,
            );
            let mut request = self.http.post(&url)
                .header("Accept", "text/event-stream")
                .json(&body);
            if !provider.api_key.is_empty() {
                request = request.bearer_auth(&provider.api_key);
            }
            let Some(response_result) = wait_or_abort_flags(request.send(), &running, &local_stop).await else {
                return Ok(None);
            };
            let response = match response_result {
                Ok(response) => response,
                Err(error) => {
                    let failure = ProviderError::Http { status: 0, body: error.to_string(), retry_after: None };
                    if failure.is_retryable() && retries < self.max_retries {
                        retries += 1;
                        let delay = self.delay_for_attempt(retries, failure.retry_after());
                        if wait_or_abort_flags(tokio::time::sleep(delay), &running, &local_stop).await.is_none() {
                            return Ok(None);
                        }
                        continue 'request;
                    }
                    return Err(failure);
                }
            };
            let status = response.status();
            if !status.is_success() {
                let retry_after = parse_retry_after(response.headers());
                let text = response.text().await.unwrap_or_default();
                let text = text.chars().take(2_000).collect::<String>();
                if options.presence_penalty.is_some() && rejects_sampling_fields(&text) {
                    options = options.minimal();
                    continue 'request;
                }
                let failure = ProviderError::Http {
                    status: status.as_u16(),
                    body: text.chars().take(400).collect(),
                    retry_after,
                };
                if failure.is_retryable() && retries < self.max_retries {
                    retries += 1;
                    let delay = self.delay_for_attempt(retries, failure.retry_after());
                    if wait_or_abort_flags(tokio::time::sleep(delay), &running, &local_stop).await.is_none() {
                        return Ok(None);
                    }
                    continue 'request;
                }
                return Err(failure);
            }

            let mut stream = response.bytes_stream();
            let mut buffer = String::new();
            let mut pending: std::collections::BTreeMap<usize, ToolCall> = std::collections::BTreeMap::new();
            let mut finish_reason: Option<String> = None;
            let mut saw_anything = false;

            loop {
                let Some(next) = wait_or_abort_flags(stream.next(), &running, &local_stop).await else {
                    return Ok(None);
                };
                let Some(chunk) = next else { break };
                let chunk = chunk.map_err(|error| ProviderError::Http { status: 0, body: error.to_string(), retry_after: None })?;
                buffer.push_str(&String::from_utf8_lossy(&chunk));
                while let Some(newline) = buffer.find('\n') {
                    let line = buffer[..newline].trim_end_matches('\r').to_string();
                    buffer.drain(..=newline);
                    let Some(payload) = line.strip_prefix("data:") else { continue };
                    let payload = payload.trim();
                    if payload.is_empty() { continue; }
                    if payload == "[DONE]" {
                        break;
                    }
                    let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) else { continue };
                    if let Some(usage) = value.get("usage") {
                        let prompt = usage.get("prompt_tokens").and_then(|v| v.as_i64()).unwrap_or(0);
                        let completion = usage.get("completion_tokens").and_then(|v| v.as_i64()).unwrap_or(0);
                        let cached = usage.pointer("/prompt_tokens_details/cached_tokens")
                            .or_else(|| usage.get("prompt_cache_hit_tokens"))
                            .and_then(|v| v.as_i64()).unwrap_or(0);
                        emit(ProviderEvent::Usage {
                            prompt_tokens: prompt,
                            completion_tokens: completion,
                            cache_hit: cached,
                            cache_miss: (prompt - cached).max(0),
                        });
                    }
                    let Some(choice) = value.pointer("/choices/0") else { continue };
                    if let Some(reason) = choice.get("finish_reason").and_then(|v| v.as_str())
                        && !reason.is_empty() { finish_reason = Some(reason.to_string()); }
                    let Some(delta) = choice.get("delta") else { continue };
                    if let Some(reasoning) = delta.get("reasoning_content").or_else(|| delta.get("reasoning"))
                        .and_then(|v| v.as_str()).filter(|v| !v.is_empty()) {
                        saw_anything = true;
                        emit(ProviderEvent::Reasoning(reasoning.to_string()));
                    }
                    if let Some(content) = delta.get("content").and_then(|v| v.as_str()).filter(|v| !v.is_empty()) {
                        saw_anything = true;
                        emit(ProviderEvent::Delta(content.to_string()));
                    }
                    if let Some(calls) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                        for (position, call) in calls.iter().enumerate() {
                            let index = call.get("index").and_then(|v| v.as_u64()).unwrap_or(position as u64) as usize;
                            let entry = pending.entry(index).or_insert_with(|| ToolCall {
                                id: String::new(), name: String::new(), arguments: String::new(),
                            });
                            if let Some(id) = call.get("id").and_then(|v| v.as_str()).filter(|v| !v.is_empty()) {
                                entry.id = id.to_string();
                            }
                            if let Some(function) = call.get("function") {
                                if let Some(name) = function.get("name").and_then(|v| v.as_str()).filter(|v| !v.is_empty()) {
                                    entry.name = name.to_string();
                                }
                                if let Some(arguments) = function.get("arguments").and_then(|v| v.as_str()) {
                                    entry.arguments.push_str(arguments);
                                }
                            }
                            saw_anything = true;
                        }
                    }
                }
            }
            if aborted_flags(&running, &local_stop) {
                return Ok(None);
            }
            for mut call in pending.into_values().filter(|call| !call.name.is_empty()) {
                if call.id.is_empty() { call.id = format!("call_{}", uuid_simple()); }
                emit(ProviderEvent::ToolCall { id: call.id, name: call.name, arguments: call.arguments });
            }
            if saw_anything {
                emit(ProviderEvent::Finished(finish_reason.clone().unwrap_or_else(|| "stop".into())));
            }
            return Ok(finish_reason);
        }
    }

    /// Single-shot text completion used by summaries, curation and judging.
    pub async fn complete(
        &self,
        provider: &Provider,
        model: &str,
        messages: &[ProviderMessage],
        running: Option<Arc<AtomicBool>>,
    ) -> Result<String, ProviderError> {
        let mut text = String::new();
        let mut failure: Option<String> = None;
        let finish = self.stream_cancellable(
            provider,
            model,
            messages,
            &[],
            None,
            running,
            |event| match event {
                ProviderEvent::Delta(chunk) => text.push_str(&chunk),
                ProviderEvent::Finished(reason) => failure = Some(reason),
                _ => {}
            },
        ).await?;
        if let Some(reason) = finish.as_deref().or(failure.as_deref())
            && reason.to_lowercase() == "content_filter"
        {
            return Err(ProviderError::EmptyResponse);
        }
        if text.trim().is_empty() {
            return Err(ProviderError::EmptyResponse);
        }
        Ok(text)
    }
}

fn aborted(running: &Option<Arc<AtomicBool>>) -> bool {
    running.as_ref().map(|flag| !flag.load(Ordering::SeqCst)).unwrap_or(false)
}

fn aborted_flags(running: &Option<Arc<AtomicBool>>, local_stop: &Option<Arc<AtomicBool>>) -> bool {
    aborted(running)
        || local_stop
            .as_ref()
            .map(|flag| flag.load(Ordering::SeqCst))
            .unwrap_or(false)
}

fn jitter_factor() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos())
        .unwrap_or(0);
    0.75 + 0.25 * ((nanos % 1000) as f64 / 999.0)
}

/// Races a future against a 50 ms cancellation poll. Works for reqwest's non-Unpin
/// response futures and for `StreamExt::next` without an extra async runtime.
pub(crate) async fn wait_or_abort<F: std::future::Future>(
    future: F,
    running: &Option<Arc<AtomicBool>>,
) -> Option<F::Output> {
    let none: Option<Arc<AtomicBool>> = None;
    wait_or_abort_flags(future, running, &none).await
}

async fn wait_or_abort_flags<F: std::future::Future>(
    future: F,
    running: &Option<Arc<AtomicBool>>,
    local_stop: &Option<Arc<AtomicBool>>,
) -> Option<F::Output> {
    if running.is_none() && local_stop.is_none() {
        return Some(future.await);
    }
    tokio::pin!(future);
    loop {
        if aborted_flags(running, local_stop) { return None; }
        let tick = tokio::time::sleep(Duration::from_millis(50));
        tokio::pin!(tick);
        tokio::select! {
            output = &mut future => return Some(output),
            _ = &mut tick => {}
        }
    }
}

fn uuid_simple() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{:016x}", nanos as u64)
}

pub fn is_transient(status: u16) -> bool {
    [408, 409, 425, 429].contains(&status) || (500..=599).contains(&status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_and_local_detection() {
        assert_eq!(chat_url("https://api.example.com/v1").as_deref(), Some("https://api.example.com/v1/chat/completions"));
        assert_eq!(chat_url("https://api.example.com/v1/").as_deref(), Some("https://api.example.com/v1/chat/completions"));
        assert_eq!(chat_url("https://api.example.com/v1/chat/completions").as_deref(), Some("https://api.example.com/v1/chat/completions"));
        assert!(is_local("http://127.0.0.1:11434/v1"));
        assert!(is_local("http://192.168.1.122:8080/v1"));
        assert!(!is_local("https://api.openai.com/v1"));
    }

    #[test]
    fn request_fields_and_sampling_retry() {
        let message = ProviderMessage::new(Role::User, "hi");
        let full = SamplingOptions::full(0.2, Some(8192));
        let payload = encode_request("m", std::slice::from_ref(&message), ReasoningLevel::Medium, &[], &full, Some("slot"), false);
        assert_eq!(payload["stream"], true);
        assert_eq!(payload["reasoning_effort"], "medium");
        assert_eq!(payload["presence_penalty"], 0.2);
        assert!(payload.get("cache_prompt").is_none());
        let minimal = encode_request("m", &[message], ReasoningLevel::Off, &[], &full.minimal(), None, true);
        assert!(minimal.get("presence_penalty").is_none());
        assert!(minimal.get("frequency_penalty").is_none());
        assert_eq!(minimal["cache_prompt"], true);
        assert!(rejects_sampling_fields(r#"{"error":{"message":"Некорректный запрос","code":"invalid_request"}}"#));
        assert!(!rejects_sampling_fields(r#"{"error":"bad"}"#));
    }

    #[test]
    fn retry_policy_uses_jitter_cap_and_retry_after() {
        let client = ProviderClient::default();
        assert_eq!(client.delay_for_attempt(1, Some(2.5)), Duration::from_secs_f64(2.5));
        assert_eq!(client.delay_for_attempt(1, Some(9999.0)), Duration::from_secs_f64(300.0));
        let first = client.delay_for_attempt(1, None).as_secs_f64();
        assert!((0.375..=0.5).contains(&first), "{first}");
        let capped = client.delay_for_attempt(20, None).as_secs_f64();
        assert!((6.0..=8.0).contains(&capped), "{capped}");
        let fixed = ProviderClient::with_retries(vec![1.5, 3.0]);
        assert_eq!(fixed.delay_for_attempt(1, None), Duration::from_secs_f64(1.5));
        assert_eq!(fixed.delay_for_attempt(2, None), Duration::from_secs_f64(3.0));
        assert_eq!(fixed.delay_for_attempt(3, None), Duration::from_secs_f64(3.0));
        let overflow = ProviderError::Http {
            status: 400,
            body: "context length exceeded".into(),
            retry_after: None,
        };
        assert!(overflow.is_context_overflow());
        assert!(!overflow.is_retryable(), "context overflow goes to compaction, not retries");
        let rate = ProviderError::Http { status: 429, body: String::new(), retry_after: Some(1.0) };
        assert!(rate.is_retryable());
        assert_eq!(rate.retry_after(), Some(1.0));
        let network = ProviderError::Http { status: 0, body: "reset".into(), retry_after: None };
        assert!(network.is_retryable());
        let bad = ProviderError::BadUrl("x".into());
        assert!(!bad.is_retryable());
    }

    #[test]
    fn local_stop_flag_aborts_and_running_flag_aborts_from_the_other_polarity() {
        let running = Some(Arc::new(AtomicBool::new(true)));
        let local = Some(Arc::new(AtomicBool::new(false)));
        assert!(!aborted_flags(&running, &local));
        local.as_ref().unwrap().store(true, Ordering::SeqCst);
        assert!(aborted_flags(&running, &local));
        let stopped = Some(Arc::new(AtomicBool::new(false)));
        let false_local = Some(Arc::new(AtomicBool::new(false)));
        assert!(aborted_flags(&stopped, &false_local));
    }

    #[tokio::test]
    async fn wait_or_abort_cancels_a_pending_future() {
        let flag = Arc::new(AtomicBool::new(true));
        let running = Some(flag.clone());
        let setter = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            flag.store(false, Ordering::SeqCst);
        });
        let started = std::time::Instant::now();
        let result = wait_or_abort(tokio::time::sleep(Duration::from_secs(10)), &running).await;
        assert!(result.is_none(), "cancelled future must return None");
        assert!(started.elapsed() < Duration::from_secs(1));
        setter.await.unwrap();
    }
}
