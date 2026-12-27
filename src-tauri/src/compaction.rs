//! Context maintenance borrowed from oh-my-pi: mechanical tool-output elision
//! (`shake`) with recoverable artifacts, recoverable prefix summarization with a
//! file-operation list, and safe cut points that never split a tool call from
//! its results.

use crate::context::{catalog_tokens, json_tokens, tokens_in, ToolSchema};
use crate::llm::{ProviderClient, ProviderMessage, Role};
use crate::models::ModelChoice;
use crate::storage::repo::{uuid_like, Artifact};
use crate::storage::{now_iso8601, sha256_hex, Storage};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

pub const PROTECT_RECENT_TOKENS: usize = 40_000;
pub const MIN_SAVINGS_TOKENS: usize = 20_000;
pub const MIN_ITEM_TOKENS: usize = 50;
pub const SUMMARY_MAX_CHARS: usize = 12_000;
pub const AUTO_CONTINUE_PROMPT: &str = "Продолжи выполнение последней просьбы пользователя. Сверься с сохранёнными последними сообщениями: если новый запрос отменяет старые планы из сводки, следуй новому. Если работа уже завершена, коротко скажи это и не придумывай новую.";

#[derive(Debug, Clone)]
pub struct ShakeConfig {
    pub protect_recent_tokens: usize,
    pub min_savings_tokens: usize,
    pub min_item_tokens: usize,
}

impl Default for ShakeConfig {
    fn default() -> Self {
        Self {
            protect_recent_tokens: PROTECT_RECENT_TOKENS,
            min_savings_tokens: MIN_SAVINGS_TOKENS,
            min_item_tokens: MIN_ITEM_TOKENS,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneStats {
    pub pruned: usize,
    pub saved_tokens: usize,
    pub artifacts: Vec<String>,
}

pub fn message_tokens(message: &ProviderMessage) -> usize {
    match message.role {
        Role::Tool => crate::context::tool_result_tokens(&message.content, message.tool_call_id.as_deref().unwrap_or("call")),
        _ => {
            let mut total = json_tokens(&message.content);
            for call in &message.tool_calls {
                total += crate::context::tool_call_tokens(&call.name, &call.arguments, &call.id);
            }
            total
        }
    }
}

pub fn estimate_messages_tokens(messages: &[ProviderMessage], schemas: &[ToolSchema]) -> usize {
    messages.iter().map(message_tokens).sum::<usize>() + catalog_tokens(schemas)
}

fn protected_tool_names(messages: &[ProviderMessage]) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    for message in messages {
        for call in &message.tool_calls {
            names.insert(call.id.clone(), call.name.clone());
        }
    }
    names
}

fn spill_tool_output(
    storage: &Storage,
    data_dir: &Path,
    workspace: &Path,
    content: &str,
) -> Result<String, String> {
    let id = uuid_like();
    let dir = data_dir.join("artifacts");
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let stored_path = dir.join(format!("shake-{id}.log"));
    std::fs::write(&stored_path, content).map_err(|error| error.to_string())?;
    let artifact = Artifact {
        id: id.clone(),
        sha256: sha256_hex(content.as_bytes()),
        name: format!("tool-output-{id}.log"),
        mime: "text/plain".into(),
        bytes: content.len() as i64,
        scope: "session".into(),
        workspace_root: Some(workspace.to_string_lossy().into_owned()),
        source: "shake".into(),
        stored_path: stored_path.to_string_lossy().into_owned(),
        created_at: now_iso8601(),
        deleted_at: None,
    };
    if let Err(error) = storage.add_artifact(artifact) {
        let _ = std::fs::remove_file(&stored_path);
        return Err(error.to_string());
    }
    Ok(id)
}

pub fn artifact_placeholder(id: &str, tokens: usize) -> String {
    format!(
        "[Вывод инструмента сохранён: local://{id} ({tokens} токенов). Полные данные доступны через artifact_read с id=\"{id}\".]"
    )
}

/// Replaces old heavy tool results with artifact references. Newest messages are
/// protected; nothing is touched unless the total estimated saving clears
/// `min_savings_tokens`. The operation is best-effort: a failed artifact write
/// leaves that message untouched.
pub fn shake_tool_outputs(
    messages: &mut [ProviderMessage],
    storage: &Storage,
    data_dir: &Path,
    workspace: &Path,
    config: &ShakeConfig,
) -> PruneStats {
    let names = protected_tool_names(messages);
    let mut protected = config.protect_recent_tokens;
    let mut candidates: Vec<(usize, usize, usize)> = Vec::new();
    for index in (0..messages.len()).rev() {
        let cost = message_tokens(&messages[index]);
        if protected > 0 {
            protected = protected.saturating_sub(cost);
            continue;
        }
        let message = &messages[index];
        if message.role != Role::Tool || message.content.starts_with("[Вывод инструмента сохранён:") {
            continue;
        }
        let name = message
            .tool_call_id
            .as_deref()
            .and_then(|id| names.get(id))
            .map(String::as_str)
            .unwrap_or("");
        if ["skill_read", "ask", "todo_read"].contains(&name) {
            continue;
        }
        if message.content.contains("План обновлён:") && message.content.chars().count() < 2_000 {
            continue;
        }
        let cost = message_tokens(message);
        if cost < config.min_item_tokens.max(1) {
            continue;
        }
        let placeholder_tokens = tokens_in(&artifact_placeholder("00000000-0000-0000-0000-000000000000", cost));
        if cost <= placeholder_tokens + 5 {
            continue;
        }
        candidates.push((index, cost, placeholder_tokens));
    }
    candidates.sort_by_key(|(index, _, _)| *index);
    let potential: usize = candidates
        .iter()
        .map(|(_, cost, placeholder)| cost.saturating_sub(*placeholder))
        .sum();
    if potential < config.min_savings_tokens {
        return PruneStats::default();
    }
    let mut stats = PruneStats::default();
    for (index, cost, _) in candidates {
        let content = messages[index].content.clone();
        match spill_tool_output(storage, data_dir, workspace, &content) {
            Ok(id) => {
                let placeholder = artifact_placeholder(&id, cost);
                let placeholder_tokens = tokens_in(&placeholder);
                let saved = cost.saturating_sub(placeholder_tokens);
                messages[index].content = placeholder;
                stats.pruned += 1;
                stats.saved_tokens += saved;
                stats.artifacts.push(id);
            }
            Err(error) => eprintln!("shake: артефакт не сохранён, вывод оставлен: {error}"),
        }
    }
    stats
}

/// Index where the recent tail starts; prefix `1..cut` is safe to summarize.
/// Returns `messages.len()` (nothing to summarize) when there is only one group.
pub fn safe_prefix_cut(messages: &[ProviderMessage], keep_tokens: usize) -> usize {
    if messages.len() <= 2 {
        return messages.len();
    }
    let mut index = messages.len();
    let mut used = 0usize;
    let mut kept_groups = 0usize;
    while index > 1 {
        // Find the start of the message group ending at `index`.
        let mut group_start = index - 1;
        if messages[group_start].role == Role::Tool {
            while group_start > 1 && messages[group_start - 1].role == Role::Tool {
                group_start -= 1;
            }
            if group_start > 0
                && messages[group_start - 1].role == Role::Assistant
                && !messages[group_start - 1].tool_calls.is_empty()
            {
                group_start -= 1;
            }
        }
        if group_start == 0 {
            break;
        }
        let group_tokens: usize = (group_start..index).map(|i| message_tokens(&messages[i])).sum();
        if used + group_tokens > keep_tokens && kept_groups > 0 {
            break;
        }
        used += group_tokens;
        kept_groups += 1;
        index = group_start;
    }
    if index <= 1 || kept_groups == 0 {
        messages.len()
    } else {
        index
    }
}

fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(limit).collect();
    clipped.push('…');
    clipped
}

pub fn transcript_for_summary(messages: &[ProviderMessage]) -> String {
    let mut out = Vec::new();
    for message in messages {
        match message.role {
            Role::System => {
                let content = message.content.trim();
                if !content.is_empty() {
                    out.push(format!("[system] {}", clip(content, 600)));
                }
            }
            Role::User => out.push(format!("[user] {}", clip(message.content.trim(), 2_000))),
            Role::Assistant => {
                let text = message.content.trim();
                if !text.is_empty() {
                    out.push(format!("[assistant] {}", clip(text, 2_000)));
                }
                for call in &message.tool_calls {
                    out.push(format!(
                        "[tool_call] {} {}",
                        call.name,
                        clip(&call.arguments, 600)
                    ));
                }
            }
            Role::Tool => {
                let name = message.tool_call_id.as_deref().unwrap_or("tool");
                out.push(format!("[tool_result {name}] {}", clip(message.content.trim(), 800)));
            }
        }
    }
    out.join("\n")
}

/// Cumulative file activity from tool calls, rendered compactly.
pub fn file_operations_block(messages: &[ProviderMessage]) -> String {
    let mut files: BTreeMap<String, (bool, bool)> = BTreeMap::new();
    let mut touch = |path: &str, read: bool, write: bool| {
        let path = path.trim();
        if path.is_empty() {
            return;
        }
        let entry = files.entry(path.to_string()).or_insert((false, false));
        entry.0 |= read;
        entry.1 |= write;
    };
    for message in messages {
        for call in &message.tool_calls {
            let args: serde_json::Value =
                serde_json::from_str(&call.arguments).unwrap_or(serde_json::Value::Null);
            let path = args.get("path").and_then(|value| value.as_str());
            match call.name.as_str() {
                "fs_read" | "doc_read" | "image_read" => {
                    if let Some(path) = path.filter(|value| *value != "." && *value != "..") {
                        touch(path, true, false);
                    }
                }
                "read_many" => {
                    if let Some(paths) = args.get("paths").and_then(|value| value.as_array()) {
                        for item in paths.iter().filter_map(|value| value.as_str()) {
                            touch(item, true, false);
                        }
                    }
                }
                "fs_write" | "edit_file" | "apply_patch" | "doc_write" | "restore_version" => {
                    if let Some(path) = path {
                        touch(path, false, true);
                    }
                }
                "fs_copy" | "fs_move" => {
                    if let Some(from) = args.get("from").and_then(|value| value.as_str()) {
                        touch(from, true, false);
                    }
                    if let Some(to) = args.get("to").and_then(|value| value.as_str()) {
                        touch(to, false, true);
                    }
                }
                _ => {}
            }
        }
    }
    if files.is_empty() {
        return String::new();
    }
    let total = files.len();
    let mut lines = Vec::new();
    for (path, (read, write)) in files.into_iter().take(20) {
        let marker = match (read, write) {
            (true, true) => "RW",
            (true, false) => "Read",
            (false, true) => "Write",
            _ => "RW",
        };
        lines.push(format!("{path} ({marker})"));
    }
    if total > 20 {
        lines.push(format!("[…{} files elided…]", total - 20));
    }
    format!("<files>\n{}\n</files>", lines.join("\n"))
}

pub fn summary_messages(messages: &[ProviderMessage], previous_summary: &str) -> Vec<ProviderMessage> {
    let transcript = transcript_for_summary(messages);
    let files = file_operations_block(messages);
    let mut system = String::from(
        "Ты сжимаешь часть истории диалога агента в фактическое саммари. Не выдумывай факты. Сохрани: цель и последнюю просьбу пользователя, требования и ограничения, принятые решения, что уже сделано и проверено, ошибки и что не сработало, открытые задачи и следующий шаг, важные файлы и команды. Убери повторы и мелкие рассуждения. Верни только текст саммари на языке диалога, без вступления и без markdown-заголовка.",
    );
    if !previous_summary.trim().is_empty() {
        system.push_str("\n\nУже есть сводка более ранней части истории — обнови и дополни её, не теряя фактов:\n");
        system.push_str(previous_summary.trim());
    }
    if !files.is_empty() {
        system.push_str("\n\nФайлы, с которыми работали (Read/Write/RW):\n");
        system.push_str(&files);
    }
    let user = format!("<conversation>\n{transcript}\n</conversation>");
    vec![
        ProviderMessage::new(Role::System, system),
        ProviderMessage::new(Role::User, user),
    ]
}

pub async fn summarize_prefix(
    client: &ProviderClient,
    candidates: &[ModelChoice],
    messages: &[ProviderMessage],
    previous_summary: &str,
    running: Option<Arc<AtomicBool>>,
) -> Result<String, String> {
    let request = summary_messages(messages, previous_summary);
    let text = crate::models::complete_with_fallbacks(client, candidates, &request, running)
        .await
        .map_err(|error| format!("саммари не получилось: {error}"))?;
    let mut summary = text.trim().to_string();
    if summary.chars().count() > SUMMARY_MAX_CHARS {
        summary = summary.chars().take(SUMMARY_MAX_CHARS).collect();
    }
    if summary.is_empty() {
        return Err("провайдер вернул пустое саммари".into());
    }
    Ok(summary)
}

/// Replaces the prefix `1..cut` with one summary message, preserving system
/// injections that were inside the summarized region so rule reminders survive.
pub fn apply_prefix_summary(messages: &mut Vec<ProviderMessage>, cut: usize, summary: &str) {
    if cut <= 1 || cut >= messages.len() {
        return;
    }
    let preserved_system: Vec<ProviderMessage> = messages[1..cut]
        .iter()
        .filter(|message| message.role == Role::System && !message.content.trim().is_empty())
        .cloned()
        .collect();
    let body = format!("[Сводка предыдущей части работы]\n{}\n[/Сводка]", summary.trim());
    let summary_message = ProviderMessage::new(Role::User, body);
    messages.drain(1..cut);
    let insert_at = 1usize.min(messages.len());
    messages.insert(insert_at, summary_message);
    for (offset, system) in preserved_system.into_iter().enumerate() {
        messages.insert(insert_at + 1 + offset, system);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ToolCall;
    use crate::context::ToolSchema;

    fn tool_msg(id: &str, content: &str) -> ProviderMessage {
        ProviderMessage::tool(content, id)
    }

    #[test]
    fn shake_skips_when_savings_are_too_small() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open_in_memory().unwrap();
        let mut messages = vec![
            ProviderMessage::new(Role::System, "system"),
            ProviderMessage::assistant("", vec![ToolCall { id: "c1".into(), name: "bash".into(), arguments: "{}".into() }]),
            tool_msg("c1", &"x".repeat(200)),
        ];
        let stats = shake_tool_outputs(
            &mut messages, &storage, dir.path(), dir.path(),
            &ShakeConfig { protect_recent_tokens: 0, min_savings_tokens: 100_000, min_item_tokens: 1 },
        );
        assert_eq!(stats.pruned, 0);
        assert!(messages[2].content.starts_with("x"));
    }

    #[test]
    fn shake_spills_old_tool_outputs_and_protects_recent() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open_in_memory().unwrap();
        let old = "old output ".repeat(200);
        let recent = "recent output ".repeat(200);
        let mut messages = vec![
            ProviderMessage::new(Role::System, "system"),
            ProviderMessage::assistant("", vec![ToolCall { id: "c1".into(), name: "bash".into(), arguments: "{}".into() }]),
            tool_msg("c1", &old),
            ProviderMessage::assistant("", vec![ToolCall { id: "c2".into(), name: "bash".into(), arguments: "{}".into() }]),
            tool_msg("c2", &recent),
        ];
        let stats = shake_tool_outputs(
            &mut messages, &storage, dir.path(), dir.path(),
            &ShakeConfig { protect_recent_tokens: 50, min_savings_tokens: 10, min_item_tokens: 1 },
        );
        assert_eq!(stats.pruned, 1);
        assert!(messages[2].content.contains("local://"));
        assert_eq!(messages[4].content, recent, "newest output stays intact");
        let id = stats.artifacts[0].clone();
        let artifact = storage.get_artifact(&id).unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(artifact.stored_path).unwrap(), old);
    }

    #[test]
    fn safe_cut_never_splits_tool_group() {
        let messages = vec![
            ProviderMessage::new(Role::System, "system"),
            ProviderMessage::new(Role::User, "goal"),
            ProviderMessage::assistant("", vec![ToolCall { id: "c1".into(), name: "fs_read".into(), arguments: "{}".into() }]),
            tool_msg("c1", &"result ".repeat(200)),
            ProviderMessage::new(Role::Assistant, "done"),
            ProviderMessage::new(Role::User, "next"),
        ];
        let cut = safe_prefix_cut(&messages, 10);
        assert!((1..messages.len()).contains(&cut));
        assert_ne!(messages[cut].role, Role::Tool, "tail must not start with a tool result");
        if cut > 1 {
            assert!(
                messages[cut - 1].role != Role::Assistant || messages[cut - 1].tool_calls.is_empty(),
                "assistant call must stay with its results"
            );
        }
    }

    #[test]
    fn file_operations_marks_read_write_and_rw() {
        let messages = vec![
            ProviderMessage::assistant("", vec![
                ToolCall { id: "1".into(), name: "fs_read".into(), arguments: r#"{"path":"a.rs"}"#.into() },
                ToolCall { id: "2".into(), name: "edit_file".into(), arguments: r#"{"path":"b.rs"}"#.into() },
                ToolCall { id: "3".into(), name: "fs_write".into(), arguments: r#"{"path":"a.rs"}"#.into() },
            ]),
        ];
        let block = file_operations_block(&messages);
        assert!(block.contains("a.rs (RW)"), "{block}");
        assert!(block.contains("b.rs (Write)"), "{block}");
    }

    #[test]
    fn apply_summary_keeps_rule_system_injection() {
        let mut messages = vec![
            ProviderMessage::new(Role::System, "main"),
            ProviderMessage::new(Role::User, "old"),
            ProviderMessage::new(Role::System, "<system-interrupt>rule</system-interrupt>"),
            ProviderMessage::new(Role::Assistant, "tail"),
        ];
        apply_prefix_summary(&mut messages, 3, "кратко");
        assert!(messages[1].content.contains("кратко"));
        assert!(messages.iter().any(|message| message.content.contains("system-interrupt")));
        assert!(messages.last().unwrap().content.contains("tail"));
    }

    #[test]
    fn estimate_messages_includes_tool_schemas() {
        let messages = vec![ProviderMessage::new(Role::User, "привет")];
        let schemas = vec![ToolSchema { name: "x".into(), description: "d".into(), parameters: serde_json::json!({"type":"object"}) }];
        assert!(estimate_messages_tokens(&messages, &schemas) > estimate_messages_tokens(&messages, &[]));
    }
}
