use harness_tauri_lib::agent::{AgentEvent, AgentLoop};
use harness_tauri_lib::llm::{ProviderClient, ProviderMessage, Role};
use harness_tauri_lib::storage::repo::{NewMessage, Provider};
use harness_tauri_lib::storage::Storage;
use harness_tauri_lib::tools::ToolRegistry;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

struct MockServer {
    base_url: String,
    bodies: Arc<Mutex<Vec<String>>>,
}

/// Tiny HTTP/1.1 mock: scripted (status, SSE chunks) per request, last entry reused.
async fn start_mock(responses: Vec<(u16, Vec<&'static str>)>) -> MockServer {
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
                let content_length: usize = headers.lines()
                    .find_map(|line| line.to_lowercase().strip_prefix("content-length:").and_then(|v| v.trim().parse().ok()))
                    .unwrap_or(0);
                while buffer.len() < header_end + content_length {
                    let n = stream.read(&mut temp).await.unwrap_or(0);
                    if n == 0 { break; }
                    buffer.extend_from_slice(&temp[..n]);
                }
                let body = String::from_utf8_lossy(&buffer[header_end..(header_end + content_length).min(buffer.len())]).to_string();
                bodies.lock().await.push(body);
                let raw_index = counter.fetch_add(1, Ordering::SeqCst);
                let index = raw_index.min(responses.len().saturating_sub(1));
                let (status, chunks) = &responses[index];
                let reason = if *status == 200 { "OK" } else { "Bad Request" };
                let mut payload = String::new();
                for chunk in chunks { payload.push_str(&format!("data: {chunk}\n\n")); }
                payload.push_str("data: [DONE]\n\n");
                let head = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(payload.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    MockServer { base_url: format!("http://127.0.0.1:{port}/v1"), bodies }
}

fn provider(base_url: &str) -> Provider {
    let mut provider = Provider::new("Stub", base_url);
    provider.models_json = Some(r#"["m"]"#.into());
    provider.default_model = Some("m".into());
    provider.reasoning_level = "maximum".into();
    provider
}

#[tokio::test]
async fn provider_retries_generic_invalid_request_without_penalties() {
    let server = start_mock(vec![
        (400, vec![r#"{"error":{"message":"Некорректный запрос: проверьте параметры и формат запроса.","code":"invalid_request"}}"#]),
        (200, vec![
            r#"{"choices":[{"delta":{"content":"ок"}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        ]),
    ]).await;
    let client = ProviderClient::with_retries(vec![]);
    let mut text = String::new();
    let mut usage_seen = false;
    client.stream(
        &provider(&server.base_url), "m",
        &[ProviderMessage::new(Role::User, "hi")], &[], None,
        |event| match event {
            harness_tauri_lib::llm::ProviderEvent::Delta(chunk) => text.push_str(&chunk),
            harness_tauri_lib::llm::ProviderEvent::Usage { .. } => usage_seen = true,
            _ => {}
        },
    ).await.unwrap();
    assert_eq!(text, "ок");
    assert!(!usage_seen);
    let bodies = server.bodies.lock().await;
    assert_eq!(bodies.len(), 2, "one retry without penalties");
    assert!(bodies[0].contains("presence_penalty"));
    assert!(bodies[0].contains("reasoning_effort"));
    assert!(!bodies[1].contains("presence_penalty"));
    assert!(!bodies[1].contains("frequency_penalty"));
}

#[tokio::test]
async fn agent_loop_exits_immediately_when_stopped() {
    use std::sync::atomic::AtomicBool;
    let mut storage = Storage::open_in_memory().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new(dir.path().to_path_buf(), dir.path().join("data"));
    let mut agent = AgentLoop::new(provider("http://127.0.0.1:9/v1"), "m", &mut registry, &mut storage);
    agent.running = Some(Arc::new(AtomicBool::new(false)));
    let mut events: Vec<AgentEvent> = Vec::new();
    let started = std::time::Instant::now();
    agent.run(vec![ProviderMessage::new(Role::User, "hi")], |event| events.push(event)).await.unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    assert!(matches!(events.last(), Some(AgentEvent::Completed)));
    assert!(!events.iter().any(|event| matches!(event, AgentEvent::Delta { .. })));
}

#[tokio::test]
async fn agent_loop_streams_delta_and_completes() {
    let server = start_mock(vec![(200, vec![
        r#"{"choices":[{"delta":{"reasoning_content":"думаю"}}]}"#,
        r#"{"choices":[{"delta":{"content":"привет"}}]}"#,
        r#"{"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":4}}}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
    ])]).await;
    let mut storage = Storage::open_in_memory().unwrap();
    storage.add_message(NewMessage { role: "user".into(), text: "hi".into(), ..Default::default() }).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new(dir.path().to_path_buf(), dir.path().join("data"));
    let mut agent = AgentLoop::new(provider(&server.base_url), "m", &mut registry, &mut storage);
    let mut events: Vec<AgentEvent> = Vec::new();
    agent.run(
        vec![
            ProviderMessage::new(Role::System, "system"),
            ProviderMessage::new(Role::User, "hi"),
        ],
        |event| events.push(event),
    ).await.unwrap();
    assert!(events.iter().any(|event| matches!(event, AgentEvent::StepStarted { step: 0 })));
    assert!(events.iter().any(|event| matches!(event, AgentEvent::Reasoning { text } if text == "думаю")));
    assert!(events.iter().any(|event| matches!(event, AgentEvent::Delta { text } if text == "привет")));
    assert!(events.iter().any(|event| matches!(event, AgentEvent::Usage { prompt_tokens: 12, completion_tokens: 3, cache_hit: 4, cache_miss: 8 })));
    assert!(matches!(events.last(), Some(AgentEvent::Completed)));
}
