//! Token estimator, window budget and context plan — ported from
//! `Core/Agent/ContextComposer.swift` and `ToolCost.swift`.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub fn tokens_in(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let (mut word, mut space, mut punctuation, mut other) = (0usize, 0usize, 0usize, 0usize);
    for ch in text.chars() {
        let value = ch as u32;
        match value {
            0x30..=0x39 | 0x41..=0x5A | 0x61..=0x7A => word += 1,
            0x20 | 0x09 | 0x0A | 0x0D => space += 1,
            0x00..=0x7F => punctuation += 1,
            _ => other += 1,
        }
    }
    let estimate = word as f64 / 3.6
        + space as f64 / 4.0
        + punctuation as f64 / 2.8
        + other as f64 / 2.1;
    (estimate.ceil() as usize).max(1)
}

pub fn json_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    match serde_json::to_string(text) {
        Ok(json) => tokens_in(&json),
        Err(_) => tokens_in(text),
    }
}

pub fn tool_call_tokens(name: &str, arguments: &str, id: &str) -> usize {
    let payload = serde_json::json!({
        "role": "assistant",
        "tool_calls": [{
            "id": id, "type": "function",
            "function": {"name": name, "arguments": arguments}
        }]
    });
    json_tokens(&payload.to_string()) + 3
}

pub fn tool_result_tokens(output: &str, id: &str) -> usize {
    let payload = serde_json::json!({
        "role": "tool", "tool_call_id": id, "content": output
    });
    json_tokens(&payload.to_string()) + 3
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

pub fn catalog_tokens(schemas: &[ToolSchema]) -> usize {
    schemas
        .iter()
        .map(|schema| {
            let payload = serde_json::json!({
                "name": schema.name,
                "description": schema.description,
                "parameters": schema.parameters
            });
            json_tokens(&payload.to_string())
        })
        .sum()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ContextMessage {
    pub id: i64,
    pub role: String,
    pub text: String,
    pub extra: String,
    pub tokens: usize,
}

impl ContextMessage {
    pub fn new(id: i64, role: &str, text: &str, extra: &str) -> Self {
        let tokens = tokens_in(text) + if extra.is_empty() { 0 } else { tokens_in(extra) };
        Self { id, role: role.into(), text: text.into(), extra: extra.into(), tokens }
    }
    pub fn with_tokens(id: i64, role: &str, text: &str, tokens: usize) -> Self {
        Self { id, role: role.into(), text: text.into(), extra: String::new(), tokens }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct WindowBudget {
    pub window: i64,
    pub output_reserve: i64,
    pub usable: i64,
    pub threshold_tokens: i64,
    pub target_tokens: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContextUsage {
    pub used_tokens: i64,
    pub context_window: i64,
    pub compacted: i64,
    pub over_threshold: bool,
}

impl ContextUsage {
    pub fn percent(&self) -> i64 {
        if self.context_window <= 0 {
            return 0;
        }
        ((self.used_tokens as f64 / self.context_window as f64 * 100.0).round() as i64)
            .clamp(0, 100)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ContextPlan {
    pub included: Vec<ContextMessage>,
    pub compacted: Vec<ContextMessage>,
    pub did_compact: bool,
    pub summary_tokens: i64,
    pub system_tokens: i64,
    pub used_tokens: i64,
    pub context_window: i64,
    pub threshold_percent: f64,
}

impl ContextPlan {
    pub fn fill_ratio(&self) -> f64 {
        if self.context_window <= 0 { 0.0 } else { self.used_tokens as f64 / self.context_window as f64 }
    }
    pub fn is_over_threshold(&self) -> bool {
        self.fill_ratio() >= self.threshold_percent / 100.0
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ContextComposer {
    pub minimum_tail_messages: usize,
    pub protected_prefix_messages: usize,
    pub minimum_tail_share: f64,
    pub minimum_tail_tokens: i64,
}

impl Default for ContextComposer {
    fn default() -> Self {
        Self {
            minimum_tail_messages: 1,
            protected_prefix_messages: 3,
            minimum_tail_share: 0.12,
            minimum_tail_tokens: 2_000,
        }
    }
}

impl ContextComposer {
    pub fn budget(&self, context_window: i64, threshold_percent: f64) -> WindowBudget {
        let window = context_window.max(1_000);
        let threshold = threshold_percent.clamp(10.0, 100.0);
        let output_reserve = ((window as f64 * 0.15) as i64).max(16_000).min(window / 2);
        let usable = window - output_reserve;
        let raw = (usable as f64 * threshold / 100.0) as i64;
        let floor = (usable / 2).max(16_000);
        let ceiling = (usable as f64 * 0.85) as i64;
        let threshold_tokens = raw.max(floor.min(ceiling)).min(ceiling);
        let target_percent = (threshold - 20.0).max(10.0);
        let raw_target = (usable as f64 * target_percent / 100.0) as i64;
        let target_floor = (usable / 3).max(8_000).min(threshold_tokens);
        let target_tokens = raw_target.max(target_floor).min(threshold_tokens);
        WindowBudget { window, output_reserve, usable, threshold_tokens, target_tokens }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn plan(
        &self,
        system_prompt: &str,
        messages: &[ContextMessage],
        context_window: i64,
        threshold_percent: f64,
        summary_tokens: i64,
        estimate_scale: f64,
        tool_tokens: i64,
    ) -> ContextPlan {
        let scaled = |n: usize| scale_tokens(n, estimate_scale);
        let system_tokens = scaled(tokens_in(system_prompt)) as i64;
        let budget_info = self.budget(context_window, threshold_percent);
        let window = budget_info.window;
        let threshold = threshold_percent.clamp(10.0, 100.0);
        let fixed = system_tokens + summary_tokens + tool_tokens;
        let all_tokens: i64 = messages.iter().map(|m| scaled(m.tokens) as i64).sum();
        let cap = if fixed + all_tokens <= budget_info.threshold_tokens {
            budget_info.threshold_tokens
        } else {
            budget_info.target_tokens
        };
        let protected_count = self.protected_prefix_messages.min(messages.len());
        let protected = &messages[..protected_count];
        let protected_tokens: i64 = protected.iter().map(|m| scaled(m.tokens) as i64).sum();
        let rest = &messages[protected_count..];
        let one_tail = rest.last().map(|m| scaled(m.tokens) as i64).unwrap_or(0);
        if fixed + protected_tokens + one_tail > cap {
            let kept = fit_suffix(messages, (cap - fixed).max(0), estimate_scale);
            let compacted = messages[..messages.len() - kept.len()].to_vec();
            let used = fixed + kept.iter().map(|m| scaled(m.tokens) as i64).sum::<i64>();
            return ContextPlan {
                included: kept, compacted, did_compact: true, summary_tokens, system_tokens,
                used_tokens: used, context_window: window, threshold_percent: threshold,
            };
        }
        let minimum_tail = &rest[rest.len().saturating_sub(self.minimum_tail_messages)..];
        let minimum_tail_tokens: i64 = minimum_tail.iter().map(|m| scaled(m.tokens) as i64).sum();
        if fixed + protected_tokens + minimum_tail_tokens <= cap {
            let mut used = fixed + protected_tokens;
            let mut index = rest.len() as isize - 1;
            let mut kept: Vec<ContextMessage> = Vec::new();
            while index >= 0 {
                let message = &rest[index as usize];
                let cost = scaled(message.tokens) as i64;
                if used + cost > cap { break; }
                used += cost;
                kept.insert(0, message.clone());
                index -= 1;
            }
            let mut aligned = kept.clone();
            while !aligned.is_empty() && aligned[0].role != "user" && index >= 0 {
                aligned.remove(0);
            }
            if aligned.is_empty() { aligned = kept.clone(); }
            let compacted = rest[..rest.len() - aligned.len()].to_vec();
            let mut included = protected.to_vec();
            included.extend(aligned.iter().cloned());
            let used_total = fixed + protected_tokens
                + aligned.iter().map(|m| scaled(m.tokens) as i64).sum::<i64>();
            return ContextPlan {
                included, compacted: compacted.clone(), did_compact: !compacted.is_empty(),
                summary_tokens, system_tokens, used_tokens: used_total,
                context_window: window, threshold_percent: threshold,
            };
        }
        let kept = fit_suffix(rest, (cap - fixed - protected_tokens).max(0), estimate_scale);
        let compacted = rest[..rest.len() - kept.len()].to_vec();
        let mut included = protected.to_vec();
        included.extend(kept.iter().cloned());
        let used_total = fixed + protected_tokens
            + kept.iter().map(|m| scaled(m.tokens) as i64).sum::<i64>();
        ContextPlan {
            included, compacted, did_compact: true, summary_tokens, system_tokens,
            used_tokens: used_total, context_window: window, threshold_percent: threshold,
        }
    }

    pub fn fits(&self, messages: &[ContextMessage], budget: i64) -> bool {
        messages.iter().map(|m| m.tokens as i64).sum::<i64>() <= budget
    }

    pub fn tail_start(&self, messages: &[ContextMessage], budget: i64) -> usize {
        let mut used = 0i64;
        let mut index = messages.len();
        while index > 0 {
            let next = used + messages[index - 1].tokens as i64;
            if next > budget && messages.len() - index >= self.minimum_tail_messages { break; }
            used = next;
            index -= 1;
        }
        while index < messages.len() && messages[index].role != "user" { index += 1; }
        index.min(messages.len().saturating_sub(self.minimum_tail_messages))
    }

    pub fn tail_budget(&self, available: i64) -> i64 {
        self.minimum_tail_tokens.max((available as f64 * self.minimum_tail_share) as i64)
    }
}

fn scale_tokens(tokens: usize, scale: f64) -> usize {
    if scale == 1.0 || scale <= 0.0 { tokens } else { (tokens as f64 * scale).ceil() as usize }
}

fn fit_suffix(messages: &[ContextMessage], budget: i64, scale: f64) -> Vec<ContextMessage> {
    let mut used = 0i64;
    let mut kept: Vec<ContextMessage> = Vec::new();
    for message in messages.iter().rev() {
        let cost = scale_tokens(message.tokens, scale) as i64;
        if used + cost > budget && !kept.is_empty() { break; }
        used += cost;
        kept.insert(0, message.clone());
    }
    kept
}

pub fn prefix_hash(system: &str, tools: &[ToolSchema]) -> String {
    let payload = serde_json::json!({
        "system": system,
        "tools": tools.iter().map(|tool| serde_json::json!({
            "name": tool.name,
            "description": tool.description,
            "parameters": tool.parameters
        })).collect::<Vec<_>>()
    });
    let bytes = serde_json::to_vec(&payload).unwrap_or_else(|_| system.as_bytes().to_vec());
    let digest = Sha256::digest(&bytes);
    digest[..8].iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn clip_block(text: &str, limit: usize) -> (String, usize) {
    if text.chars().count() <= limit { return (text.to_string(), 0); }
    let head: String = text.chars().take(limit).collect();
    let cut = match head.rfind('\n') {
        Some(index) => head[..index].to_string(),
        None => head,
    };
    let omitted = text.chars().count() - cut.chars().count();
    (cut, omitted)
}

pub fn omitted_line(count: usize) -> String {
    format!("…ещё {count} символов не показано")
}
