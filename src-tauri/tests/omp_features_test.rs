use harness_tauri_lib::agent::{AgentEvent, AgentLoop};
use harness_tauri_lib::llm::{ProviderClient, ProviderMessage, Role, ToolCall};
use harness_tauri_lib::memory;
use harness_tauri_lib::models::ModelChoice;
use harness_tauri_lib::rules::RuleSet;
use harness_tauri_lib::storage::repo::{NewMessage, Provider, INTERRUPTED_MESSAGE_WARNING};
use harness_tauri_lib::storage::Storage;
use harness_tauri_lib::tools::{AskBridge, ToolRegistry, ToolResult};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

#[derive(Clone)]
enum MockResponse {
    Sse(Vec<String>),
    TruncatedSse(Vec<String>, usize),
    Http(u16, Vec<(String, String)>, String),
}

struct MockServer {
    base_url: String,
    bodies: Arc<Mutex<Vec<String>>>,
}

async fn start_mock(responses: Vec<MockResponse>) -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let shared_bodies = bodies.clone();
    let responses = Arc::new(responses);
    let counter = Arc::new(AtomicUsize::new(0));
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else { break };
            let bodies = shared_bodies.clone();
            let responses = responses.clone();
            let counter = counter.clone();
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
                let content_length: usize = headers
                    .lines()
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
                let body = String::from_utf8_lossy(
                    &buffer[header_end..(header_end + content_length).min(buffer.len())],
                )
                .to_string();
                bodies.lock().await.push(body);
                let index = counter.fetch_add(1, Ordering::SeqCst).min(responses.len().saturating_sub(1));
                match &responses[index] {
                    MockResponse::Sse(chunks) => {
                        let mut payload = String::new();
                        for chunk in chunks {
                            payload.push_str(&format!("data: {chunk}\n\n"));
                        }
                        payload.push_str("data: [DONE]\n\n");
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(payload.as_bytes()).await;
                    }
                    MockResponse::TruncatedSse(chunks, extra) => {
                        let mut payload = String::new();
                        for chunk in chunks {
                            payload.push_str(&format!("data: {chunk}\n\n"));
                        }
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len() + extra
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(payload.as_bytes()).await;
                    }
                    MockResponse::Http(status, headers, body) => {
                        let reason = match status {
                            429 => "Too Many Requests",
                            500 => "Internal Server Error",
                            503 => "Service Unavailable",
                            _ => "Error",
                        };
                        let mut head = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                            body.len()
                        );
                        for (key, value) in headers {
                            head.push_str(&format!("{key}: {value}\r\n"));
                        }
                        head.push_str("\r\n");
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(body.as_bytes()).await;
                    }
                }
                let _ = stream.shutdown().await;
            });
        }
    });
    MockServer { base_url: format!("http://127.0.0.1:{port}/v1"), bodies }
}

fn provider(id: &str, base_url: &str, model: &str) -> Provider {
    let mut provider = Provider::new("Stub", base_url);
    provider.id = id.into();
    provider.models_json = Some(serde_json::to_string(&vec![model]).unwrap());
    provider.default_model = Some(model.into());
    provider.reasoning_level = "off".into();
    provider
}

fn text_sse(text: &str) -> MockResponse {
    MockResponse::Sse(vec![
        json!({"choices":[{"delta":{"content":text}}]}).to_string(),
        json!({"choices":[{"delta":{},"finish_reason":"stop"}]}).to_string(),
    ])
}

fn tool_sse(index: usize, name: &str, arguments: &str) -> MockResponse {
    MockResponse::Sse(vec![
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":format!("call_{index}"),"type":"function","function":{"name":name,"arguments":arguments}}]}}]}).to_string(),
        json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}).to_string(),
    ])
}

fn quick_client() -> ProviderClient {
    ProviderClient::with_policy(0, 0.0, 0.0)
}

#[tokio::test]
async fn stream_continues_after_midstream_disconnect_without_duplicating_text() {
    let first_chunk = json!({"choices":[{"delta":{"content":"начало "}}]}).to_string();
    let server = start_mock(vec![
        MockResponse::TruncatedSse(vec![first_chunk], 128),
        text_sse("продолжение"),
    ]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new(dir.path().to_path_buf(), dir.path().join("data"));
    registry.embedder = None;
    let mut storage = Storage::open_in_memory().unwrap();
    let mut agent = AgentLoop::new(provider("p", &server.base_url, "m"), "m", &mut registry, &mut storage);
    agent.client = quick_client();
    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run(vec![ProviderMessage::new(Role::User, "hi")], |event| events.push(event))
        .await
        .unwrap();
    let bodies = server.bodies.lock().await;
    assert_eq!(bodies.len(), 2, "one continuation request");
    assert!(bodies[1].contains("начало "), "partial text becomes assistant message");
    assert!(bodies[1].contains("оборвалось"), "continuation note is injected");
    let text: String = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Delta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "начало продолжение");
    assert!(matches!(events.last(), Some(AgentEvent::Completed)));
}

#[tokio::test]
async fn provider_retry_after_header_and_transient_status_retry() {
    let server = start_mock(vec![
        MockResponse::Http(
            429,
            vec![("Retry-After".into(), "0".into())],
            "{\"error\":\"rate limited\"}".into(),
        ),
        text_sse("ок"),
    ]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new(dir.path().to_path_buf(), dir.path().join("data"));
    registry.embedder = None;
    let mut storage = Storage::open_in_memory().unwrap();
    let mut agent = AgentLoop::new(provider("p", &server.base_url, "m"), "m", &mut registry, &mut storage);
    agent.client = ProviderClient::with_policy(2, 0.0, 0.0);
    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run(vec![ProviderMessage::new(Role::User, "hi")], |event| events.push(event))
        .await
        .unwrap();
    assert_eq!(server.bodies.lock().await.len(), 2);
    assert!(events.iter().any(|event| matches!(event, AgentEvent::Delta { text } if text == "ок")));
}

#[tokio::test]
async fn fallback_provider_takes_turn_after_primary_failure() {
    let primary_server = start_mock(vec![MockResponse::Http(
        503,
        vec![],
        "{\"error\":\"overloaded\"}".into(),
    )]).await;
    let backup_server = start_mock(vec![text_sse("резерв")]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new(dir.path().to_path_buf(), dir.path().join("data"));
    registry.embedder = None;
    let mut storage = Storage::open_in_memory().unwrap();
    let mut agent = AgentLoop::new(provider("p1", &primary_server.base_url, "m1"), "m1", &mut registry, &mut storage);
    agent.client = quick_client();
    agent.fallback_candidates = vec![ModelChoice {
        provider: provider("p2", &backup_server.base_url, "m2"),
        model: "m2".into(),
    }];
    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run(vec![ProviderMessage::new(Role::User, "hi")], |event| events.push(event))
        .await
        .unwrap();
    assert_eq!(primary_server.bodies.lock().await.len(), 1);
    let backup_bodies = backup_server.bodies.lock().await;
    assert_eq!(backup_bodies.len(), 1);
    assert!(backup_bodies[0].contains("\"model\":\"m2\""), "{}", backup_bodies[0]);
    assert!(events.iter().any(|event| matches!(event, AgentEvent::Delta { text } if text == "резерв")));
}

#[tokio::test]
async fn tsr_rule_interrupts_answer_retracts_text_and_injects_rule() {
    let server = start_mock(vec![text_sse("Box::leak"), text_sse("Arc<str>")]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new(dir.path().to_path_buf(), dir.path().join("data"));
    registry.embedder = None;
    let mut storage = Storage::open_in_memory().unwrap();
    let mut agent = AgentLoop::new(provider("p", &server.base_url, "m"), "m", &mut registry, &mut storage);
    agent.client = quick_client();
    agent.rules = RuleSet::from_markdown(&[(
        "no-leak",
        "---\ncondition: Box::leak\n---\nНе используй Box::leak в продакшене.",
    )])
    .unwrap();
    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run(vec![ProviderMessage::new(Role::User, "hi")], |event| events.push(event))
        .await
        .unwrap();
    let bodies = server.bodies.lock().await;
    assert_eq!(bodies.len(), 2);
    assert!(bodies[1].contains("system-interrupt"), "{}", bodies[1]);
    assert!(bodies[1].contains("Не используй Box::leak"));
    assert!(events.iter().any(|event| matches!(event, AgentEvent::Retract { text_chars, .. } if *text_chars == 9)));
    assert!(events.iter().any(|event| matches!(event, AgentEvent::Delta { text } if text == "Arc<str>")));
}

#[tokio::test]
async fn non_interrupting_tool_rule_adds_reminder_for_next_step() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("note.txt"), "hello\n").unwrap();
    let server = start_mock(vec![
        tool_sse(0, "fs_read", r#"{"path":"note.txt"}"#),
        text_sse("готово"),
    ]).await;
    let mut registry = ToolRegistry::new(dir.path().to_path_buf(), dir.path().join("data"));
    registry.embedder = None;
    let mut storage = Storage::open_in_memory().unwrap();
    let mut agent = AgentLoop::new(provider("p", &server.base_url, "m"), "m", &mut registry, &mut storage);
    agent.client = quick_client();
    agent.rules = RuleSet::from_markdown(&[(
        "note-rule",
        "---\ncondition: note\\.txt\nscope: tool:fs_read\ninterruptMode: never\n---\nСпрашивай перед чтением note.txt.",
    )])
    .unwrap();
    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run(vec![ProviderMessage::new(Role::User, "hi")], |event| events.push(event))
        .await
        .unwrap();
    let bodies = server.bodies.lock().await;
    assert_eq!(bodies.len(), 2);
    assert!(bodies[1].contains("system-reminder"), "{}", bodies[1]);
    assert!(bodies[1].contains("Спрашивай перед чтением"));
    assert!(events.iter().any(|event| matches!(event, AgentEvent::ToolFinished { is_error, .. } if !*is_error)));
}

#[tokio::test]
async fn failed_todo_update_adds_retry_reminder() {
    let server = start_mock(vec![
        tool_sse(0, "todowrite", r#"{"complete":[]}"#),
        text_sse("готово"),
    ]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new(dir.path().to_path_buf(), dir.path().join("data"));
    registry.embedder = None;
    let mut storage = Storage::open_in_memory().unwrap();
    let mut agent = AgentLoop::new(provider("p", &server.base_url, "m"), "m", &mut registry, &mut storage);
    agent.client = quick_client();
    agent.run(vec![ProviderMessage::new(Role::User, "hi")], |_| {}).await.unwrap();
    let bodies = server.bodies.lock().await;
    assert_eq!(bodies.len(), 2);
    assert!(bodies[1].contains("Обновление плана не применилось"), "{}", bodies[1]);
}

#[test]
fn interrupted_chat_message_recovery_preserves_partial_and_closes_empty() {
    let storage = Storage::open_in_memory().unwrap();
    let now = "2026-12-27T10:00:00Z";
    let partial = storage
        .add_message(NewMessage {
            role: "assistant".into(),
            text: String::new(),
            status: "running".into(),
            ..Default::default()
        })
        .unwrap();
    storage
        .update_message_progress(
            partial.id,
            "часть ответа",
            Some("думал"),
            Some(r#"[{"type":"toolStarted","name":"fs_read"}]"#),
            now,
        )
        .unwrap();
    let stored = storage.get_message(partial.id).unwrap().unwrap();
    assert_eq!(stored.text, "часть ответа");
    assert_eq!(stored.status, "running");
    let empty = storage
        .add_message(NewMessage {
            role: "assistant".into(),
            text: String::new(),
            status: "running".into(),
            ..Default::default()
        })
        .unwrap();
    let complete = storage
        .add_message(NewMessage {
            role: "assistant".into(),
            text: "готово".into(),
            ..Default::default()
        })
        .unwrap();

    let closed = storage.recover_interrupted_messages("2026-12-27T11:00:00Z").unwrap();
    assert_eq!(closed, 2);
    let recovered = storage.get_message(partial.id).unwrap().unwrap();
    assert_eq!(recovered.status, "interrupted");
    assert_eq!(recovered.text, "часть ответа");
    assert_eq!(recovered.reasoning.as_deref(), Some("думал"));
    assert!(recovered.tools.as_deref().unwrap().contains("fs_read"));
    assert_eq!(recovered.warning.as_deref(), Some(INTERRUPTED_MESSAGE_WARNING));
    let empty = storage.get_message(empty.id).unwrap().unwrap();
    assert_eq!(empty.status, "interrupted");
    assert_eq!(empty.text, "_Ответ прерван._");
    assert_eq!(storage.get_message(complete.id).unwrap().unwrap().status, "complete");
    assert_eq!(storage.recover_interrupted_messages("2026-12-27T11:01:00Z").unwrap(), 0);
}

#[tokio::test]
async fn memory_curation_extracts_facts_redacts_secrets_and_writes_project_decisions() {
    let reply = "```json\n{\"facts\":[{\"text\":\"Пользователь живёт в Казани\",\"area\":\"about\",\"kind\":\"fact\",\"important\":false},{\"text\":\"пароль password=hunter2\",\"area\":\"fact\"}],\"decisions\":[{\"category\":\"architecture\",\"text\":\"Проект на Rust + Tauri\"},{\"category\":\"bogus\",\"text\":\"ignore\"}]}\n```";
    let server = start_mock(vec![text_sse(reply)]).await;
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut storage = Storage::open_in_memory().unwrap();
    storage
        .add_message(NewMessage {
            role: "user".into(),
            text: "Я живу в Казани. Решили: проект на Rust + Tauri.".into(),
            ..Default::default()
        })
        .unwrap();
    storage
        .add_message(NewMessage {
            role: "assistant".into(),
            text: "Понял.".into(),
            ..Default::default()
        })
        .unwrap();
    let choice = ModelChoice {
        provider: provider("p", &server.base_url, "small"),
        model: "small".into(),
    };
    let outcome = memory::curate_memory(&mut storage, &data_dir, &workspace, std::slice::from_ref(&choice), 0, None)
        .await
        .unwrap();
    assert_eq!(outcome.facts_added, 1, "secret-bearing fact is skipped");
    assert_eq!(outcome.decisions_added, 1);
    assert_eq!(outcome.last_id, 2);
    let items = storage.list_memories(false).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].content, "Пользователь живёт в Казани");
    assert_eq!(items[0].area, "about");
    assert_eq!(items[0].source.as_deref(), Some("curation"));
    let block = memory::project_decisions_block(&data_dir, &workspace, 4_000);
    assert!(block.contains("Проект на Rust + Tauri"), "{block}");
    assert!(!block.contains("ignore"));

    let second = memory::curate_memory(&mut storage, &data_dir, &workspace, std::slice::from_ref(&choice), 0, None)
        .await
        .unwrap();
    assert_eq!(second.facts_added, 0);
    assert_eq!(second.facts_existing, 1);
    assert_eq!(second.decisions_added, 0, "decision dedup");
}

#[tokio::test]
async fn learn_tool_saves_lesson_and_managed_skill_and_project_skills_are_found() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(workspace.join(".agents/skills/project-skill")).unwrap();
    std::fs::write(
        workspace.join(".agents/skills/project-skill/SKILL.md"),
        "---\nname: Project Skill\n---\nProject skill body",
    )
    .unwrap();
    std::fs::create_dir_all(workspace.join(".agents/rules")).unwrap();
    std::fs::write(
        workspace.join(".agents/rules/style.md"),
        "---\nalwaysApply: true\n---\nПиши по-русски.",
    )
    .unwrap();
    let mut storage = Storage::open_in_memory().unwrap();
    let mut registry = ToolRegistry::new(workspace.clone(), data_dir.clone());
    registry.embedder = None;
    let call = |name: &str, args: Value| ToolCall {
        id: "call-1".into(),
        name: name.into(),
        arguments: args.to_string(),
    };
    let learned = registry
        .execute(
            &mut storage,
            &call(
                "learn",
                json!({
                    "memory": "Перед сборкой Tauri проверяй cargo clippy --release",
                    "context": "сборка",
                    "skill": {
                        "action": "create",
                        "name": "tauri-check",
                        "description": "Проверка сборки Tauri",
                        "body": "1. pnpm build\n2. cargo clippy --release --all-targets"
                    }
                }),
            ),
        )
        .await;
    assert!(!learned.is_error, "{}", learned.output);
    assert!(data_dir.join("config/learned-skills/tauri-check.json").exists());
    let memories = storage.list_memories(false).unwrap();
    assert!(memories.iter().any(|item| item.area == "lessons" && item.source.as_deref() == Some("learn")));
    let duplicate = registry
        .execute(
            &mut storage,
            &call(
                "learn",
                json!({
                    "memory": "Перед сборкой Tauri проверяй cargo clippy --release",
                    "skill": {"action": "create", "name": "tauri-check", "description": "x", "body": "y"}
                }),
            ),
        )
        .await;
    assert!(!duplicate.is_error, "{}", duplicate.output);
    assert!(duplicate.output.contains("уже существует"), "{}", duplicate.output);

    let listed = registry.execute(&mut storage, &call("skill_list", json!({}))).await;
    assert!(listed.output.contains("project-skill"), "{}", listed.output);
    let read = registry
        .execute(&mut storage, &call("skill_read", json!({"name": "project-skill"})))
        .await;
    assert!(!read.is_error, "{}", read.output);
    assert!(read.output.contains("Project skill body"));
    let rules = RuleSet::load(&data_dir, &workspace);
    assert!(rules.prompt_block().contains("Пиши по-русски."));
}

#[tokio::test]
async fn fs_read_selectors_anchor_hash_and_edit_file_reject_stale_or_missing_text() {
    let dir = tempfile::tempdir().unwrap();
    let mut storage = Storage::open_in_memory().unwrap();
    let mut registry = ToolRegistry::new(dir.path().to_path_buf(), dir.path().join("data"));
    registry.embedder = None;
    let content: String = (1..=20).map(|index| format!("line {index}\n")).collect();
    std::fs::write(dir.path().join("file.txt"), &content).unwrap();
    let call = |name: &str, args: Value| ToolCall {
        id: "call-1".into(),
        name: name.into(),
        arguments: args.to_string(),
    };

    let full = registry
        .execute(&mut storage, &call("fs_read", json!({"path": "file.txt"})))
        .await;
    assert!(!full.is_error, "{}", full.output);
    let first_line = full.output.lines().next().unwrap();
    assert!(first_line.starts_with("[file.txt#") && first_line.ends_with(']'), "{first_line}");
    let tag = first_line.trim_start_matches("[file.txt#").trim_end_matches(']').to_string();
    assert!(full.output.contains("   1: line 1"));

    let range = registry
        .execute(&mut storage, &call("fs_read", json!({"path": "file.txt:3-5"})))
        .await;
    assert!(range.output.contains("   3: line 3"));
    assert!(range.output.contains("   5: line 5"));
    assert!(!range.output.contains("   1: line 1"));

    let tail = registry
        .execute(&mut storage, &call("fs_read", json!({"path": "file.txt:-2"})))
        .await;
    assert!(tail.output.contains("  19: line 19"));
    assert!(tail.output.contains("  20: line 20"));
    assert!(!tail.output.contains("   1: line 1"));

    let multi = registry
        .execute(&mut storage, &call("fs_read", json!({"path": "file.txt:2-2,4-5"})))
        .await;
    assert!(multi.output.contains("   2: line 2"));
    assert!(multi.output.contains("   5: line 5"));
    assert!(!multi.output.contains("   3: line 3"));

    let raw = registry
        .execute(&mut storage, &call("fs_read", json!({"path": "file.txt:raw"})))
        .await;
    assert_eq!(raw.output, content);

    let stale = registry
        .execute(
            &mut storage,
            &call(
                "edit_file",
                json!({"path": "file.txt", "old_text": "line 1", "new_text": "changed", "expected_hash": "0000"}),
            ),
        )
        .await;
    assert!(stale.is_error, "{}", stale.output);
    assert_eq!(std::fs::read_to_string(dir.path().join("file.txt")).unwrap(), content);

    let edited = registry
        .execute(
            &mut storage,
            &call(
                "edit_file",
                json!({"path": "file.txt", "old_text": "line 1", "new_text": "changed", "expected_hash": tag}),
            ),
        )
        .await;
    assert!(!edited.is_error, "{}", edited.output);
    assert!(edited.output.contains("якорь #"));
    assert!(std::fs::read_to_string(dir.path().join("file.txt")).unwrap().starts_with("changed\n"));

    let missing = registry
        .execute(
            &mut storage,
            &call("edit_file", json!({"path": "file.txt", "old_text": "нет такой строки", "new_text": "x"})),
        )
        .await;
    assert!(missing.is_error, "missing old_text must not silently no-op");
    assert!(std::fs::read_to_string(dir.path().join("file.txt")).unwrap().starts_with("changed\n"));

    let old_tag = registry
        .execute(
            &mut storage,
            &call("edit_file", json!({"path": "file.txt", "old_text": "line 2", "new_text": "x", "expected_hash": tag})),
        )
        .await;
    assert!(old_tag.is_error, "old anchor must be rejected after the file changed");
}

#[tokio::test]
async fn fs_read_returns_structural_summary_for_large_source() {
    let dir = tempfile::tempdir().unwrap();
    let mut storage = Storage::open_in_memory().unwrap();
    let mut registry = ToolRegistry::new(dir.path().to_path_buf(), dir.path().join("data"));
    registry.embedder = None;
    let mut source = String::new();
    for index in 1..=340 {
        if index % 20 == 1 {
            source.push_str(&format!("pub fn handler_{index}() {{\n"));
        } else {
            source.push_str(&format!("    let value_{index} = {index};\n"));
        }
    }
    source.push_str("}\n");
    std::fs::write(dir.path().join("big.rs"), &source).unwrap();
    let call = |name: &str, args: Value| ToolCall {
        id: "call-1".into(),
        name: name.into(),
        arguments: args.to_string(),
    };
    let summary = registry
        .execute(&mut storage, &call("fs_read", json!({"path": "big.rs"})))
        .await;
    assert!(!summary.is_error, "{}", summary.output);
    assert!(summary.output.contains("структурное саммари"), "{}", summary.output);
    assert!(summary.output.contains("handler_1"), "{}", summary.output);
    assert!(summary.output.contains("перечитай диапазоны"), "{}", summary.output);
    // Explicit :summary also works and :50-60 bypasses the summary.
    let explicit = registry
        .execute(&mut storage, &call("fs_read", json!({"path": "big.rs:summary"})))
        .await;
    assert!(explicit.output.contains("структурное саммари"));
    let slice = registry
        .execute(&mut storage, &call("fs_read", json!({"path": "big.rs:50-52"})))
        .await;
    assert!(slice.output.contains("  50:"));
    assert!(!slice.output.contains("структурное саммари"));
}

#[tokio::test]
async fn ask_tool_returns_structured_answer_and_fails_without_ui() {
    let dir = tempfile::tempdir().unwrap();
    let mut storage = Storage::open_in_memory().unwrap();
    let mut registry = ToolRegistry::new(dir.path().to_path_buf(), dir.path().join("data"));
    registry.embedder = None;
    let call = |args: Value| ToolCall {
        id: "call-1".into(),
        name: "ask".into(),
        arguments: args.to_string(),
    };
    let unavailable = registry
        .execute(&mut storage, &call(json!({"question": "Выбрать?"})))
        .await;
    assert!(unavailable.is_error, "no UI bridge must fail instead of hanging");

    let pending: harness_tauri_lib::tools::AskPending =
        Arc::new(Mutex::new(HashMap::new()));
    let pending_for_emit = pending.clone();
    let emit: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |payload| {
        let id = payload["id"].as_str().unwrap_or("").to_string();
        let pending = pending_for_emit.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            if let Some(sender) = pending.lock().await.remove(&id) {
                let _ = sender.send(json!({"selected": ["Да"], "text": "уточнение"}));
            }
        });
    });
    registry.ask = Some(AskBridge::new(pending.clone(), Some(emit)));
    let answered = registry
        .execute(
            &mut storage,
            &call(json!({
                "question": "Продолжить?",
                "options": [{"label": "Да", "recommended": true}, {"label": "Нет"}],
                "allow_custom": true
            })),
        )
        .await;
    assert!(!answered.is_error, "{}", answered.output);
    assert!(answered.output.contains("выбор: Да"), "{}", answered.output);
    assert!(answered.output.contains("текст: уточнение"), "{}", answered.output);
    assert!(pending.lock().await.is_empty(), "pending request is cleaned up");
}

#[tokio::test]
async fn todo_append_view_drop_and_abandoned_alias() {
    let dir = tempfile::tempdir().unwrap();
    let mut storage = Storage::open_in_memory().unwrap();
    let mut registry = ToolRegistry::new(dir.path().to_path_buf(), dir.path().join("data"));
    registry.embedder = None;
    let call = |args: Value| ToolCall {
        id: "call-1".into(),
        name: "todowrite".into(),
        arguments: args.to_string(),
    };
    let init = registry
        .execute(&mut storage, &call(json!({"items": [{"text": "первый", "status": "active"}]})))
        .await;
    assert!(!init.is_error, "{}", init.output);
    let appended = registry
        .execute(&mut storage, &call(json!({"op": "append", "items": ["второй"]})))
        .await;
    assert!(!appended.is_error, "{}", appended.output);
    assert!(appended.output.contains("[ ] второй"), "{}", appended.output);
    let duplicate = registry
        .execute(&mut storage, &call(json!({"op": "append", "items": ["второй"]})))
        .await;
    assert!(duplicate.is_error);
    let view = registry
        .execute(&mut storage, &call(json!({"op": "view"})))
        .await;
    assert!(view.output.contains("[~] первый"));
    let dropped = registry
        .execute(&mut storage, &call(json!({"op": "drop", "indices": [1], "reason": "не нужно"})))
        .await;
    assert!(!dropped.is_error, "{}", dropped.output);
    assert!(dropped.output.contains("[-] первый"), "{}", dropped.output);
    let aliased = registry
        .execute(&mut storage, &call(json!({"update": [{"index": 2, "status": "abandoned"}]})))
        .await;
    assert!(!aliased.is_error, "{}", aliased.output);
    assert!(aliased.output.contains("[-] второй"), "{}", aliased.output);
}

#[tokio::test]
async fn summarize_prefix_uses_cheap_model_and_includes_file_operations() {
    let server = start_mock(vec![text_sse("SUMMARY-TEXT")]).await;
    let dir = tempfile::tempdir().unwrap();
    let messages = [
        ProviderMessage::new(Role::System, "system"),
        ProviderMessage::new(Role::User, "old request"),
        ProviderMessage::assistant(
            "",
            vec![ToolCall {
                id: "1".into(),
                name: "fs_read".into(),
                arguments: r#"{"path":"src/a.rs"}"#.into(),
            }],
        ),
        ProviderMessage::tool("tool output", "1"),
        ProviderMessage::new(Role::Assistant, "done"),
    ];
    let choice = ModelChoice {
        provider: provider("p", &server.base_url, "small"),
        model: "small".into(),
    };
    let summary = harness_tauri_lib::compaction::summarize_prefix(
        &ProviderClient::with_policy(0, 0.0, 0.0),
        &[choice],
        &messages[1..4],
        "",
        None,
    )
    .await
    .unwrap();
    assert_eq!(summary, "SUMMARY-TEXT");
    let bodies = server.bodies.lock().await;
    assert!(bodies[0].contains("src/a.rs"), "{}", bodies[0]);
    assert!(!bodies[0].contains("reasoning_effort"), "summary runs with reasoning off");
    let _ = dir;
}

#[test]
fn result_helper_is_used() {
    let ok: ToolResult = ToolResult::ok("x");
    assert!(!ok.is_error);
}
