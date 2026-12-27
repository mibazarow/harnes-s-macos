use harness_tauri_lib::agent::{AgentEvent, AgentLoop};
use harness_tauri_lib::llm::{ProviderMessage, Role};
use harness_tauri_lib::safety::{
    AssistantTextSanitizer, CapabilityClaimGuard, FalseSuccessGuard, LoopGuard, NoAttemptGuard,
    RepetitionGuard,
};
use harness_tauri_lib::storage::repo::{NewMessage, Provider, SubagentTask};
use harness_tauri_lib::storage::Storage;
use harness_tauri_lib::tools::ToolRegistry;
use serde_json::json;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

struct MockServer {
    base_url: String,
    bodies: Arc<Mutex<Vec<String>>>,
}

/// Mock SSE server: each response is a list of JSON chunks; the last response is reused.
async fn start_mock(responses: Vec<Vec<String>>) -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let shared_bodies = bodies.clone();
    let responses = Arc::new(responses);
    let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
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
                let raw_index = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let index = raw_index.min(responses.len().saturating_sub(1));
                let mut payload = String::new();
                for chunk in &responses[index] {
                    payload.push_str(&format!("data: {chunk}\n\n"));
                }
                payload.push_str("data: [DONE]\n\n");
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
    MockServer { base_url: format!("http://127.0.0.1:{port}/v1"), bodies }
}

fn provider(base_url: &str) -> Provider {
    let mut provider = Provider::new("Stub", base_url);
    provider.models_json = Some(r#"["m"]"#.into());
    provider.default_model = Some("m".into());
    provider.reasoning_level = "maximum".into();
    provider
}

fn tool_response(index: usize, name: &str, arguments: &str) -> Vec<String> {
    vec![
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":format!("call_{index}"),"type":"function","function":{"name":name,"arguments":arguments}}]}}]}).to_string(),
        json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}).to_string(),
    ]
}

fn text_response(text: &str) -> Vec<String> {
    vec![
        json!({"choices":[{"delta":{"content":text}}]}).to_string(),
        json!({"choices":[{"delta":{},"finish_reason":"stop"}]}).to_string(),
    ]
}

fn length_reasoning_response(reasoning: &str) -> Vec<String> {
    vec![
        json!({"choices":[{"delta":{"reasoning_content":reasoning}}]}).to_string(),
        json!({"choices":[{"delta":{},"finish_reason":"length"}]}).to_string(),
    ]
}

#[tokio::test]
async fn max_steps_none_lets_fifty_tool_steps_finish() {
    let dir = tempfile::tempdir().unwrap();
    for index in 0..50 {
        std::fs::write(dir.path().join(format!("file{index}.txt")), format!("content-{index}")).unwrap();
    }
    let mut responses: Vec<Vec<String>> = (0..50)
        .map(|index| tool_response(index, "fs_read", &format!(r#"{{"path":"file{index}.txt"}}"#)))
        .collect();
    responses.push(text_response("готово"));
    let server = start_mock(responses).await;
    let mut storage = Storage::open_in_memory().unwrap();
    let mut registry = ToolRegistry::new(dir.path().to_path_buf(), dir.path().join("data"));
    registry.embedder = None;
    let mut agent = AgentLoop::new(provider(&server.base_url), "m", &mut registry, &mut storage);
    agent.max_steps = None;
    let mut events: Vec<AgentEvent> = Vec::new();
    agent.run(
        vec![
            ProviderMessage::new(Role::System, "system"),
            ProviderMessage::new(Role::User, "сделай"),
        ],
        |event| events.push(event),
    ).await.unwrap();
    assert_eq!(server.bodies.lock().await.len(), 51);
    assert!(!events.iter().any(|event| matches!(event, AgentEvent::Delta { text } if text.contains("предохранителя"))));
    assert!(events.iter().any(|event| matches!(event, AgentEvent::Delta { text } if text == "готово")));
    assert!(matches!(events.last(), Some(AgentEvent::Completed)));
}

#[tokio::test]
async fn max_steps_three_writes_the_fuse_text() {
    let dir = tempfile::tempdir().unwrap();
    for index in 0..3 {
        std::fs::write(dir.path().join(format!("file{index}.txt")), format!("content-{index}")).unwrap();
    }
    let responses: Vec<Vec<String>> = (0..3)
        .map(|index| tool_response(index, "fs_read", &format!(r#"{{"path":"file{index}.txt"}}"#)))
        .collect();
    let server = start_mock(responses).await;
    let mut storage = Storage::open_in_memory().unwrap();
    let mut registry = ToolRegistry::new(dir.path().to_path_buf(), dir.path().join("data"));
    registry.embedder = None;
    let mut agent = AgentLoop::new(provider(&server.base_url), "m", &mut registry, &mut storage);
    agent.max_steps = Some(3);
    let mut events: Vec<AgentEvent> = Vec::new();
    agent.run(vec![ProviderMessage::new(Role::User, "сделай")], |event| events.push(event)).await.unwrap();
    assert_eq!(server.bodies.lock().await.len(), 3);
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Delta { text }
            if text.contains("Дошёл до предохранителя в 3 шагов. Работа не завершена")
    )));
    assert!(matches!(events.last(), Some(AgentEvent::Completed)));
}

#[tokio::test]
async fn length_with_reasoning_retries_once_then_truncates() {
    let server = start_mock(vec![
        length_reasoning_response("думаю-1"),
        length_reasoning_response("думаю-2"),
    ]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut storage = Storage::open_in_memory().unwrap();
    let mut registry = ToolRegistry::new(dir.path().to_path_buf(), dir.path().join("data"));
    registry.embedder = None;
    let mut agent = AgentLoop::new(provider(&server.base_url), "m", &mut registry, &mut storage);
    agent.max_steps = None;
    let mut events: Vec<AgentEvent> = Vec::new();
    agent.run(vec![ProviderMessage::new(Role::User, "hi")], |event| events.push(event)).await.unwrap();
    assert_eq!(server.bodies.lock().await.len(), 2, "exactly one retry");
    assert!(events.iter().any(|event| matches!(event, AgentEvent::Reasoning { text } if text == "думаю-1")));
    assert!(events.iter().any(|event| matches!(event, AgentEvent::Truncated { reason } if reason == "length")));
    assert!(matches!(events.last(), Some(AgentEvent::Completed)));
}

#[tokio::test]
async fn length_with_reasoning_retry_can_succeed() {
    let server = start_mock(vec![
        length_reasoning_response("думаю"),
        text_response("ок"),
    ]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut storage = Storage::open_in_memory().unwrap();
    let mut registry = ToolRegistry::new(dir.path().to_path_buf(), dir.path().join("data"));
    registry.embedder = None;
    let mut agent = AgentLoop::new(provider(&server.base_url), "m", &mut registry, &mut storage);
    agent.max_steps = None;
    let mut events: Vec<AgentEvent> = Vec::new();
    agent.run(vec![ProviderMessage::new(Role::User, "hi")], |event| events.push(event)).await.unwrap();
    assert_eq!(server.bodies.lock().await.len(), 2);
    assert!(!events.iter().any(|event| matches!(event, AgentEvent::Truncated { .. })));
    assert!(events.iter().any(|event| matches!(event, AgentEvent::Delta { text } if text == "ок")));
}

#[tokio::test]
async fn content_filter_is_not_retried_and_carries_its_reason() {
    let response = vec![
        json!({"choices":[{"delta":{"content":"часть"}}]}).to_string(),
        json!({"choices":[{"delta":{},"finish_reason":"content_filter"}]}).to_string(),
    ];
    let server = start_mock(vec![response]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut storage = Storage::open_in_memory().unwrap();
    let mut registry = ToolRegistry::new(dir.path().to_path_buf(), dir.path().join("data"));
    registry.embedder = None;
    let mut agent = AgentLoop::new(provider(&server.base_url), "m", &mut registry, &mut storage);
    agent.max_steps = None;
    let mut events: Vec<AgentEvent> = Vec::new();
    agent.run(vec![ProviderMessage::new(Role::User, "hi")], |event| events.push(event)).await.unwrap();
    assert_eq!(server.bodies.lock().await.len(), 1);
    assert!(events.iter().any(|event| matches!(event, AgentEvent::Truncated { reason } if reason == "content_filter")));
}

#[tokio::test]
async fn no_attempt_guard_adds_one_corrective_request() {
    let server = start_mock(vec![
        text_response("Я не могу это сделать."),
        text_response("Я не могу это сделать."),
    ]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut storage = Storage::open_in_memory().unwrap();
    let mut registry = ToolRegistry::new(dir.path().to_path_buf(), dir.path().join("data"));
    registry.embedder = None;
    let mut agent = AgentLoop::new(provider(&server.base_url), "m", &mut registry, &mut storage);
    agent.max_steps = None;
    let mut events: Vec<AgentEvent> = Vec::new();
    agent.run(
        vec![
            ProviderMessage::new(Role::System, "system"),
            ProviderMessage::new(Role::User, "создай файл отчёта"),
        ],
        |event| events.push(event),
    ).await.unwrap();
    let bodies = server.bodies.lock().await;
    assert_eq!(bodies.len(), 2, "one corrective turn, never a loop");
    assert!(bodies[1].contains("Ты ещё не попробовал ни одного инструмента"));
    assert!(matches!(events.last(), Some(AgentEvent::Completed)));
}

#[test]
fn repetition_guard_catches_block_line_and_word_loops() {
    let repeated = |unit: &str, times: usize| unit.repeat(times);
    assert!(RepetitionGuard::is_looping(&format!(
        "Сначала я проверю файл. {}",
        repeated("Нужно проверить конфигурацию сборки. ", 8)
    )));
    assert!(RepetitionGuard::is_looping(&format!(
        "Вот результат:\n{}",
        repeated("и снова проверяю и снова проверяю. ", 10)
    )));
    let line = "- проверить, что сборка проходит без ошибок и предупреждений";
    assert!(RepetitionGuard::is_looping(&format!(
        "План:\n{}",
        [line; 8].join("\n")
    )));
    let intro = repeated("Сначала опишу, что уже сделано и что осталось. ", 12);
    assert!(RepetitionGuard::is_looping(&format!(
        "{intro}Проверяю {}",
        vec!["снова"; 20].join(" ")
    )));
    assert!(!RepetitionGuard::is_looping("Готово."));
    assert!(!RepetitionGuard::is_looping(""));
    assert!(!RepetitionGuard::is_looping(&format!("Раздел первый\n\n{}\n\nРаздел второй", repeated("-----", 30))));
    assert!(!RepetitionGuard::is_looping(&format!("Текст ответа.\n{}Продолжение.", repeated("\n", 200))));
    let head = "Начинаю проверку. Файл на месте, права в порядке.";
    let text = format!("{head} {}", repeated("Дальше проверяю ещё раз то же самое. ", 24));
    let trimmed = RepetitionGuard::trimmed(&text);
    assert!(trimmed.starts_with("Начинаю проверку"));
    assert!(trimmed.chars().count() < text.chars().count());
    assert!(!RepetitionGuard::is_looping(&trimmed));
    let healthy = "Короткий нормальный ответ без повторов.";
    assert_eq!(RepetitionGuard::trimmed(healthy), healthy);
}

#[test]
fn no_attempt_guard_detects_only_action_refusals_without_tools() {
    assert!(NoAttemptGuard::should_correct(
        Some("создай файл отчёта в папке"),
        0,
        "Я не могу это сделать."
    ));
    assert!(!NoAttemptGuard::should_correct(
        Some("объясни, как устроен процесс сборки"),
        0,
        "Сборка идёт в два этапа. Без пересборки модулей не получится применить правку."
    ));
    let long = format!("{}Я не могу это сделать.", "Объяснение. ".repeat(60));
    assert!(!NoAttemptGuard::should_correct(Some("создай файл отчёта"), 0, &long));
    assert!(!NoAttemptGuard::should_correct(Some("создай файл"), 3, "Я не могу это сделать."));
    assert!(NoAttemptGuard::corrective_message().contains("инструментами. Если"));
}

#[test]
fn loop_guard_detects_repeat_cycle_and_thrash() {
    let mut repeat = LoopGuard::default();
    assert!(!repeat.record("fs_read(a)".into(), "ok#1".into()));
    assert!(!repeat.record("fs_read(a)".into(), "ok#1".into()));
    assert!(repeat.record("fs_read(a)".into(), "ok#1".into()));

    let mut progressing = LoopGuard::default();
    for index in 1..=10 {
        assert!(!progressing.record("bash(poll)".into(), format!("ok#{index}")));
    }

    let mut two = LoopGuard::default();
    assert!(!two.record("fs_read(a)".into(), "ok#1".into()));
    assert!(!two.record("edit_file(a)".into(), "ok#2".into()));
    assert!(!two.record("fs_read(a)".into(), "ok#1".into()));
    assert!(two.record("edit_file(a)".into(), "ok#2".into()), "A B A B");

    let mut three = LoopGuard::default();
    assert!(!three.record("fs_read(a)".into(), "ok#1".into()));
    assert!(!three.record("edit_file(a)".into(), "ok#2".into()));
    assert!(!three.record("bash(test)".into(), "ok#3".into()));
    assert!(!three.record("fs_read(a)".into(), "ok#1".into()));
    assert!(!three.record("edit_file(a)".into(), "ok#2".into()));
    assert!(three.record("bash(test)".into(), "ok#3".into()), "A B C A B C");

    let mut changing = LoopGuard::default();
    for index in 1..=6 {
        assert!(!changing.record("fs_read(a)".into(), format!("ok#{index}")));
        assert!(!changing.record("bash(test)".into(), format!("fail#{index}")));
    }

    let mut different = LoopGuard::default();
    for index in 1..=12 {
        assert!(!different.record(format!("fs_read(file{index})"), format!("ok#{index}")));
    }

    let outputs = ["sed -n '118,197p'", "sed -n '44p'", "grep -n Guard"];
    let mut thrash = LoopGuard::default();
    let mut fired = false;
    for round in 0..4 {
        for (index, _output) in outputs.iter().enumerate() {
            if thrash.record(format!("bash({}{index})", outputs[round % 3]), "bash#0#обрезанный вывод".into()) {
                fired = true;
            }
        }
    }
    assert!(fired, "thrashing one tool with changing arguments: {outputs:?}");

    let mut honest = LoopGuard::default();
    for index in 1..=12 {
        assert!(!honest.record(format!("bash(cmd{index})"), format!("bash#0#вывод{index}")));
    }
}

#[test]
fn false_success_and_capability_guards_match_swift() {
    let note = |user: &str, answer: &str, tools: usize, errored: bool| {
        FalseSuccessGuard::note(user, answer, tools, errored)
    };
    assert!(note("Создай файл note.txt в рабочей папке", "Готово, создал файл note.txt.", 0, false).is_some());
    assert!(note("Удали папку build", "Удалил.", 0, false).is_some());
    assert_eq!(
        note("Удали файл", "Готово, удалил.", 1, true).as_deref(),
        Some(FalseSuccessGuard::FAILED_TOOL_NOTE)
    );
    assert!(note("Сделай архив проекта", "Архив создан, лежит в artifacts.", 0, false).is_some());
    assert!(note(
        "Как в Swift создаётся файл и когда он готов к записи?",
        "Файл создаётся через FileManager; готово к записи означает, что дескриптор открыт.",
        0,
        false
    ).is_none());
    let long = format!("{} Я создал файл, но это было в примере кода.", "Объяснение того, как устроена запись в файл. ".repeat(30));
    assert!(note("Создай файл и объясни", &long, 0, false).is_none());
    assert!(note("А если я удалю файл, что произойдёт?", "Готово — но это только теория.", 0, false).is_none());
    assert!(note("Создай файл", "Файл можно создать через FileManager.", 0, false).is_none());
    assert!(note("Создай файл", "", 0, false).is_none());
    assert!(FalseSuccessGuard::looks_like_action_request("Создай файл note.txt"));
    assert!(FalseSuccessGuard::looks_like_action_request("Так, удали папку build"));
    assert!(FalseSuccessGuard::looks_like_action_request("Можешь добавить сюда тест?"));
    assert!(FalseSuccessGuard::looks_like_action_request("Проверяй сайт каждый час"));
    assert!(!FalseSuccessGuard::looks_like_action_request("Как создаётся файл?"));
    assert!(!FalseSuccessGuard::looks_like_action_request("Что такое удаление файла"));

    assert_eq!(
        CapabilityClaimGuard::note("Я отправил письмо Ивану").as_deref(),
        Some("отправка почты и SMS не поддерживается")
    );
    assert_eq!(
        CapabilityClaimGuard::note("Я позвонил в офис").as_deref(),
        Some("звонки не поддерживаются")
    );
    assert!(CapabilityClaimGuard::note("Всё готово").is_none());
}

#[test]
fn assistant_text_sanitizer_strips_internal_markers() {
    let raw = "<thinking>секрет</thinking>Ответ:\nМне нужно вызвать инструмент\n<analysis>хвост";
    let clean = AssistantTextSanitizer::sanitize_realtime(raw);
    assert_eq!(clean, "Ответ:");
    assert_eq!(AssistantTextSanitizer::sanitize("Размышляю: привет\n\nМир"), "Мир");
    assert_eq!(AssistantTextSanitizer::sanitize("[reasoning] скрыто\nТекст"), "Текст");
    assert_eq!(AssistantTextSanitizer::sanitize("Текст\n\n\n\nЕщё"), "Текст\n\nЕщё");
}

#[test]
fn message_warning_roundtrips_and_old_rows_read_null() {
    let storage = Storage::open_in_memory().unwrap();
    let saved = storage
        .add_message(NewMessage {
            role: "assistant".into(),
            text: "часть".into(),
            reasoning: Some("думал".into()),
            warning: Some("Ответ обрезан".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(saved.warning.as_deref(), Some("Ответ обрезан"));
    assert_eq!(
        storage.get_message(saved.id).unwrap().unwrap().warning.as_deref(),
        Some("Ответ обрезан")
    );
    // A row written by an older client without the warning column value.
    storage.conn.execute(
        "INSERT INTO messages (role, text, created_at, status) VALUES ('assistant', 'старое', '2026-01-01T00:00:00Z', 'complete')",
        [],
    ).unwrap();
    let id = storage.conn.last_insert_rowid();
    let old = storage.get_message(id).unwrap().unwrap();
    assert_eq!(old.text, "старое");
    assert_eq!(old.warning, None);
    let has_column: bool = storage.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('messages') WHERE name = 'warning')",
        [],
        |row| row.get(0),
    ).unwrap();
    assert!(has_column, "migration v47 adds messages.warning");
}

#[test]
fn message_attachments_roundtrip_and_old_rows_read_null() {
    let storage = Storage::open_in_memory().unwrap();
    let json = r#"[{"name":"pic.png","path":"/tmp/pic.png","kind":"image","byteCount":12}]"#;
    let saved = storage
        .add_message(NewMessage {
            role: "user".into(),
            text: "смотри".into(),
            attachments: Some(json.into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(saved.attachments.as_deref(), Some(json));
    assert_eq!(
        storage.get_message(saved.id).unwrap().unwrap().attachments.as_deref(),
        Some(json)
    );
    storage.conn.execute(
        "INSERT INTO messages (role, text, created_at, status) VALUES ('user', 'старое', '2026-01-01T00:00:00Z', 'complete')",
        [],
    ).unwrap();
    let id = storage.conn.last_insert_rowid();
    assert_eq!(storage.get_message(id).unwrap().unwrap().attachments, None);
    let has_column: bool = storage.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('messages') WHERE name = 'attachments')",
        [],
        |row| row.get(0),
    ).unwrap();
    assert!(has_column, "migration v48 adds messages.attachments");
}

#[test]
fn subagent_tasks_roundtrip_and_interrupted_recovery() {
    let storage = Storage::open_in_memory().unwrap();
    let task = storage
        .add_subagent_task(SubagentTask {
            id: "t1".into(),
            prompt: "сделай".into(),
            summary: "fallback".into(),
            status: "running".into(),
            error: None,
            request_message_id: Some(1),
            report_message_id: None,
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            finished_at: None,
        })
        .unwrap();
    assert_eq!(task.status, "running");
    storage
        .update_subagent_task_summary("t1", "починить сборку", "2026-01-01T00:00:01Z")
        .unwrap();
    assert_eq!(
        storage.get_subagent_task("t1").unwrap().unwrap().summary,
        "починить сборку"
    );
    storage
        .add_subagent_task(SubagentTask {
            id: "t2".into(),
            prompt: "вторая".into(),
            summary: "вторая".into(),
            status: "running".into(),
            error: None,
            request_message_id: Some(2),
            report_message_id: None,
            created_at: "2026-01-01T00:00:02Z".into(),
            updated_at: "2026-01-01T00:00:02Z".into(),
            finished_at: None,
        })
        .unwrap();
    assert_eq!(
        storage.recover_interrupted_subagent_tasks("2026-01-01T00:00:03Z").unwrap(),
        2
    );
    let recovered = storage.get_subagent_task("t2").unwrap().unwrap();
    assert_eq!(recovered.status, "failed");
    assert!(recovered.error.unwrap_or_default().contains("Прервано"));
    assert_eq!(recovered.finished_at.as_deref(), Some("2026-01-01T00:00:03Z"));
    assert_eq!(storage.recover_interrupted_subagent_tasks("2026-01-01T00:00:04Z").unwrap(), 0);

    storage
        .finish_subagent_task("t1", "complete", None, Some(7), "2026-01-01T00:00:05Z")
        .unwrap();
    let done = storage.get_subagent_task("t1").unwrap().unwrap();
    assert_eq!(done.status, "complete");
    assert_eq!(done.report_message_id, Some(7));
    assert_eq!(storage.list_subagent_tasks(10).unwrap().len(), 2);
    let message = storage
        .add_message(NewMessage {
            role: "assistant".into(),
            text: "отчёт".into(),
            kind: Some("subagent_report".into()),
            task_id: Some("t1".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(message.kind.as_deref(), Some("subagent_report"));
    assert_eq!(message.task_id.as_deref(), Some("t1"));
}
