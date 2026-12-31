use harness_tauri_lib::audit;
use harness_tauri_lib::embeddings::{hash_vector, Embedder, OllamaEmbedder};
use harness_tauri_lib::llm::ToolCall;
use harness_tauri_lib::storage::Storage;
use harness_tauri_lib::tools::browser_cdp;
use harness_tauri_lib::tools::macro_lang::{parse_script, MACRO_STEP_LIMIT};
use harness_tauri_lib::tools::portable::BrowserState;
use harness_tauri_lib::tools::{operation_hash, ToolRegistry};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn make_registry(workspace: &std::path::Path) -> ToolRegistry {
    let mut registry = ToolRegistry::new(workspace.to_path_buf(), workspace.join("data"));
    registry.embedder = None;
    registry
}

async fn call(registry: &mut ToolRegistry, storage: &mut Storage, name: &str, args: Value) -> harness_tauri_lib::tools::ToolResult {
    registry.execute(storage, &ToolCall {
        id: "test-call".into(),
        name: name.into(),
        arguments: args.to_string(),
    }).await
}

fn start_http(body: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    format!("http://127.0.0.1:{port}/")
}

struct CountingEmbedder {
    calls: Arc<AtomicUsize>,
    texts: Arc<AtomicUsize>,
}

impl Embedder for CountingEmbedder {
    fn name(&self) -> &'static str { "embeddinggemma-2-test" }
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.texts.fetch_add(texts.len(), Ordering::SeqCst);
        Ok(texts.iter().map(|text| hash_vector(text)).collect())
    }
}

#[test]
fn macro_parser_handles_swift_commands_comments_and_generic_tools() {
    let script = r#"
# comment
click 640,400
dclick -10,20
type "привет \"мир\"\n"
key cmd+shift+z x3
wait 0.5
highlight 1,2,30,40
fs_list path="src" limit=10
"#;
    let steps = parse_script(script).unwrap();
    let names: Vec<&str> = steps.iter().map(|step| step.call.name.as_str()).collect();
    assert_eq!(names, vec!["mouse", "mouse", "keyboard", "keyboard", "keyboard", "keyboard", "__wait", "ui", "fs_list"]);
    let click: Value = serde_json::from_str(&steps[0].call.arguments).unwrap();
    assert_eq!(click["action"], "click");
    assert_eq!(click["x"], 640);
    let dclick: Value = serde_json::from_str(&steps[1].call.arguments).unwrap();
    assert_eq!(dclick["action"], "double_click");
    assert_eq!(dclick["x"], -10);
    let typed: Value = serde_json::from_str(&steps[2].call.arguments).unwrap();
    assert_eq!(typed["text"], "привет \"мир\"\n");
    let wait: Value = serde_json::from_str(&steps[6].call.arguments).unwrap();
    assert!((wait["seconds"].as_f64().unwrap() - 0.5).abs() < 1e-6);
    let generic: Value = serde_json::from_str(&steps[8].call.arguments).unwrap();
    assert_eq!(generic["path"], "src");
    assert_eq!(generic["limit"], 10);

    let invalid = parse_script("wait 0.01\nbogus 1,2\n").unwrap_err();
    assert_eq!(invalid.line, 2);
    assert_eq!(invalid.text, "bogus 1,2");
    assert_eq!(parse_script("// comment\n\nwait 0.01").unwrap().len(), 1);
    let too_many = (0..=MACRO_STEP_LIMIT).map(|_| "move 1,1").collect::<Vec<_>>().join("\n");
    assert!(parse_script(&too_many).is_ok());
}

#[tokio::test]
async fn macro_runs_steps_through_registry_and_stops_on_first_error() {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = make_registry(dir.path());
    let mut storage = Storage::open_in_memory().unwrap();
    let script = "# create folder\nwait 0.01\nfs_mkdir path=\"sub\"\nfs_list path=\".\"";
    let result = call(&mut registry, &mut storage, "macro", json!({"script": script})).await;
    assert!(!result.is_error, "{}", result.output);
    assert!(result.output.contains("Выполнено 3 из 3"), "{}", result.output);
    assert!(result.output.contains("создано"), "{}", result.output);
    assert!(result.output.contains("sub"), "{}", result.output);
    assert!(dir.path().join("sub").is_dir());
    let actions = storage.list_actions(50).unwrap();
    assert!(actions.iter().any(|entry| entry.tool == "fs_mkdir"));
    assert!(actions.iter().any(|entry| entry.tool == "fs_list"));

    let failing = "fs_read path=\"missing.txt\"\nfs_list path=\".\"";
    let result = call(&mut registry, &mut storage, "macro", json!({"script": failing})).await;
    assert!(result.is_error);
    assert!(result.output.contains("Остановился на шаге 1"), "{}", result.output);
    assert!(result.output.contains("fs_read"), "{}", result.output);
    let actions = storage.list_actions(100).unwrap();
    assert_eq!(actions.iter().filter(|entry| entry.tool == "fs_list").count(), 1, "step after error must not run");
}

#[tokio::test]
async fn fs_grep_supports_glob_mode_case_literal_context_and_limit() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/a.swift"), "let Alpha = 1\nlet beta = 2\nlet alpha_two = 3\nlet gamma = 4\n").unwrap();
    std::fs::write(dir.path().join("src/b.txt"), "alpha in text\nnothing\n").unwrap();
    std::fs::write(dir.path().join("src/c.md"), "# Heading\nfunc alpha() {}\n").unwrap();
    std::fs::write(dir.path().join("src/lit.txt"), "a+b literal\nother\n").unwrap();
    std::fs::write(dir.path().join("src/context.txt"), "one\ntwo\nmatch here\nthree\nfour\n").unwrap();
    let mut registry = make_registry(dir.path());
    let mut storage = Storage::open_in_memory().unwrap();

    let matches = call(&mut registry, &mut storage, "fs_grep", json!({"pattern": "alpha", "ignore_case": true})).await;
    assert!(!matches.is_error, "{}", matches.output);
    assert!(matches.output.contains("src/a.swift:1:"), "{}", matches.output);
    assert!(matches.output.contains("src/a.swift:3:"), "{}", matches.output);

    let glob = call(&mut registry, &mut storage, "fs_grep", json!({"pattern": "alpha", "ignore_case": true, "glob": "*.swift"})).await;
    assert!(!glob.is_error, "{}", glob.output);
    assert!(glob.output.contains("src/a.swift"));
    assert!(!glob.output.contains("src/b.txt"), "{}", glob.output);

    let literal = call(&mut registry, &mut storage, "fs_grep", json!({"pattern": "a+b", "literal": true})).await;
    assert!(!literal.is_error, "{}", literal.output);
    assert!(literal.output.contains("src/lit.txt:1:a+b literal"), "{}", literal.output);

    let count = call(&mut registry, &mut storage, "fs_grep", json!({"pattern": "alpha", "ignore_case": true, "mode": "count", "glob": "*.swift"})).await;
    assert!(!count.is_error, "{}", count.output);
    assert!(count.output.contains("Всего: 2 в 1 файлах"), "{}", count.output);

    let context = call(&mut registry, &mut storage, "fs_grep", json!({"pattern": "match", "before": 1, "after": 1})).await;
    assert!(!context.is_error, "{}", context.output);
    assert!(context.output.contains("two"), "{}", context.output);
    assert!(context.output.contains("match here"), "{}", context.output);
    assert!(context.output.contains("three"), "{}", context.output);

    let outline = call(&mut registry, &mut storage, "fs_grep", json!({"pattern": "x", "mode": "outline", "glob": "*.md"})).await;
    assert!(!outline.is_error, "{}", outline.output);
    assert!(outline.output.contains("src/c.md:"), "{}", outline.output);
    assert!(outline.output.contains("# Heading"), "{}", outline.output);
    assert!(outline.output.contains("func alpha"), "{}", outline.output);

    let limited = call(&mut registry, &mut storage, "fs_grep", json!({"pattern": "a", "limit": 1})).await;
    assert!(!limited.is_error, "{}", limited.output);
    assert!(limited.output.contains("показаны первые 1"), "{}", limited.output);
}

#[tokio::test]
async fn search_code_regex_without_index_and_ollama_fallback() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("code.rs"), "pub fn alpha_handler() { let value = 42; }\n").unwrap();
    let mut registry = make_registry(dir.path());
    let mut storage = Storage::open_in_memory().unwrap();
    let result = call(&mut registry, &mut storage, "search_code", json!({"query": "alpha_handler"})).await;
    assert!(!result.is_error, "{}", result.output);
    assert!(result.output.contains("Режим поиска: regex"), "{}", result.output);
    assert!(result.output.contains("code.rs"), "{}", result.output);

    let mut registry = make_registry(dir.path());
    registry.embedder = Some(Box::new(OllamaEmbedder::new("http://127.0.0.1:9", "embeddinggemma")));
    let result = call(&mut registry, &mut storage, "search_code", json!({"query": "alpha_handler"})).await;
    assert!(!result.is_error, "{}", result.output);
    assert!(result.output.contains("Режим поиска: regex"), "{}", result.output);
    assert!(result.output.contains("alpha_handler"), "{}", result.output);
}

#[tokio::test]
async fn index_workspace_chunks_embeds_hybrid_search_and_is_incremental() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("code.rs");
    std::fs::write(&file, "pub fn alpha_handler() {\n    let value = 42;\n    println!(\"alpha\");\n}\n").unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let texts = Arc::new(AtomicUsize::new(0));
    let mut registry = make_registry(dir.path());
    registry.embedder = Some(Box::new(CountingEmbedder { calls: calls.clone(), texts: texts.clone() }));
    let mut storage = Storage::open_in_memory().unwrap();

    let indexed = call(&mut registry, &mut storage, "index_workspace", json!({})).await;
    assert!(!indexed.is_error, "{}", indexed.output);
    assert!(indexed.output.contains("Фрагментов:"), "{}", indexed.output);
    assert!(indexed.output.contains("векторов посчитано:"), "{}", indexed.output);
    assert!(calls.load(Ordering::SeqCst) >= 1);
    let chunk: (String, Option<String>, Option<i64>, Option<i64>, String) = storage.conn.query_row(
        "SELECT content, subject, line_start, line_end, source FROM memory WHERE scope = 'workspace' AND kind = 'code' LIMIT 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
    ).unwrap();
    assert!(chunk.0.contains("alpha_handler"));
    assert_eq!(chunk.1.as_deref(), Some("fn alpha_handler"));
    assert_eq!(chunk.2, Some(1));
    assert!(chunk.3.unwrap() >= 4);
    assert!(chunk.4.ends_with("code.rs"));
    let vector_count: i64 = storage.conn.query_row(
        "SELECT COUNT(*) FROM embeddings WHERE ref_kind = 'memory' AND text_hash IS NOT NULL",
        [],
        |row| row.get(0),
    ).unwrap();
    assert!(vector_count >= 1);

    let hybrid = call(&mut registry, &mut storage, "search_code", json!({"query": "alpha_handler"})).await;
    assert!(!hybrid.is_error, "{}", hybrid.output);
    assert!(hybrid.output.contains("Режим поиска: hybrid"), "{}", hybrid.output);
    assert!(hybrid.output.contains("code.rs"), "{}", hybrid.output);

    let calls_after_first = calls.load(Ordering::SeqCst);
    let texts_after_first = texts.load(Ordering::SeqCst);
    let second = call(&mut registry, &mut storage, "index_workspace", json!({})).await;
    assert!(!second.is_error, "{}", second.output);
    assert!(second.output.contains("Изменений нет"), "{}", second.output);
    assert_eq!(calls.load(Ordering::SeqCst), calls_after_first, "unchanged file must not re-embed");
    assert_eq!(texts.load(Ordering::SeqCst), texts_after_first);
}

#[test]
fn browser_cdp_missing_engine_returns_hint_and_http_fallback_reads_page() {
    let dir = tempfile::tempdir().unwrap();
    assert!(browser_cdp::launch_arguments(&dir.path().join("browser-profile"), 9222)
        .iter()
        .any(|arg| arg == "--remote-debugging-port=9222"));
    assert!(browser_cdp::launch_arguments(&dir.path().join("browser-profile"), 9222)
        .iter()
        .any(|arg| arg.starts_with("--user-data-dir=")));

    struct DisableSystemBrowser;
    impl Drop for DisableSystemBrowser {
        fn drop(&mut self) {
            unsafe { std::env::remove_var("HARNESS_BROWSER_DISABLE_SYSTEM"); }
        }
    }
    // Force the missing-engine path even on machines with system Chromium/Chrome installed.
    unsafe { std::env::set_var("HARNESS_BROWSER_DISABLE_SYSTEM", "1"); }
    let _disable_system_browser = DisableSystemBrowser;
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut browser = BrowserState::default();
    let missing = runtime.block_on(browser.execute_with_data_dir(&json!({"action": "eval", "expression": "1+1"}), dir.path()));
    let error = missing.unwrap_err();
    assert!(error.contains("--remote-debugging-port=9222"), "{error}");
    assert!(error.contains("--user-data-dir"), "{error}");

    let url = start_http("<html><title>Test Page</title><body><p>Hello fallback</p></body></html>");
    let mut browser = BrowserState::default();
    let ok = runtime.block_on(browser.execute_with_data_dir(&json!({"action": "goto", "url": url}), dir.path())).unwrap();
    assert!(ok.contains("Test Page"), "{ok}");
    assert!(ok.contains("Hello fallback"), "{ok}");
}

#[tokio::test]
async fn journal_records_actions_operations_latency_and_masks_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = make_registry(dir.path());
    let mut storage = Storage::open_in_memory().unwrap();

    let listed = call(&mut registry, &mut storage, "fs_list", json!({"path": "."})).await;
    assert!(!listed.is_error, "{}", listed.output);
    let actions = storage.list_actions(10).unwrap();
    assert_eq!(actions[0].tool, "fs_list");
    assert_eq!(actions[0].outcome, "done");
    let operations = storage.list_operations(10).unwrap();
    assert_eq!(operations[0].tool, "fs_list");
    assert_eq!(operations[0].state, "succeeded");
    assert!(operations[0].finished_at.is_some());
    let latency = std::fs::read_to_string(dir.path().join("data/logs/latency.log")).unwrap();
    assert!(latency.contains("tool=fs_list"), "{latency}");
    assert!(latency.contains("duration_ms="), "{latency}");
    assert!(latency.contains("start="), "{latency}");

    let logs = call(&mut registry, &mut storage, "app_logs", json!({"name": "latency.log"})).await;
    assert!(!logs.is_error, "{}", logs.output);
    assert!(logs.output.contains("tool=fs_list"), "{}", logs.output);

    let secret = "canary-secret-value-12345";
    let saved = call(&mut registry, &mut storage, "secret_save", json!({
        "alias": "canary-alias", "value": secret, "note": "test"
    })).await;
    assert!(!saved.is_error, "{}", saved.output);
    let actions = storage.list_actions(20).unwrap();
    let secret_action = actions.iter().find(|entry| entry.tool == "secret_save").unwrap();
    assert!(!secret_action.args_summary.contains(secret), "{}", secret_action.args_summary);
    assert!(secret_action.args_summary.contains("<redacted>"), "{}", secret_action.args_summary);
    let latency = std::fs::read_to_string(dir.path().join("data/logs/latency.log")).unwrap();
    assert!(!latency.contains(secret));

    let _ = call(&mut registry, &mut storage, "keyboard", json!({
        "action": "type", "text": secret
    })).await;
    let ui = std::fs::read_to_string(dir.path().join("data/logs/ui_actions.log")).unwrap();
    assert!(ui.contains("\"tool\":\"keyboard\""), "{ui}");
    assert!(ui.contains("textLength"), "{ui}");
    assert!(!ui.contains(secret), "{ui}");
    let observed = call(&mut registry, &mut storage, "observe", json!({"action": "status"})).await;
    assert!(!observed.is_error);
    assert!(observed.output.contains("\"tool\":\"keyboard\""), "{}", observed.output);
    let direct = audit::summary("keyboard", &format!("{{\"action\":\"type\",\"text\":\"{secret}\"}}"));
    assert!(!direct.contains(secret), "{direct}");
    assert!(direct.contains("textLength"), "{direct}");
}

#[tokio::test]
async fn journal_refuses_duplicate_active_operation_and_continues_after_finish() {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = make_registry(dir.path());
    let mut storage = Storage::open_in_memory().unwrap();
    let args = json!({"path": "."});
    let hash = operation_hash("fs_list", dir.path(), &args.to_string());
    let blocking = storage.claim_operation("fs_list", &hash, "op-block", Some(&dir.path().to_string_lossy()), None).unwrap();

    let refused = call(&mut registry, &mut storage, "fs_list", args.clone()).await;
    assert!(refused.is_error);
    assert!(refused.output.contains("ещё выполняется"), "{}", refused.output);

    storage.finish_operation(blocking.id, "succeeded", "done", None).unwrap();
    let allowed = call(&mut registry, &mut storage, "fs_list", args).await;
    assert!(!allowed.is_error, "{}", allowed.output);
}

#[tokio::test]
async fn journal_write_failure_does_not_break_tool_call_and_secret_reveal_is_not_logged() {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = make_registry(dir.path());
    let mut storage = Storage::open_in_memory().unwrap();
    let secret = "reveal-canary-secret-999";
    let _ = call(&mut registry, &mut storage, "secret_save", json!({
        "alias": "reveal-canary", "value": secret
    })).await;
    let _ = call(&mut registry, &mut storage, "secret_get", json!({
        "alias": "reveal-canary", "reveal": true
    })).await;
    let operations = storage.list_operations(20).unwrap();
    let reveal_operation = operations.iter().find(|op| op.tool == "secret_get").unwrap();
    assert!(reveal_operation.note.as_deref().unwrap_or("").contains("<redacted>"));
    assert!(!reveal_operation.note.as_deref().unwrap_or("").contains(secret));
    let actions = storage.list_actions(20).unwrap();
    for action in actions {
        assert!(!action.args_summary.contains(secret));
        assert!(!action.error.as_deref().unwrap_or("").contains(secret));
    }

    storage.conn.execute_batch("DROP TABLE operations; DROP TABLE actions;").unwrap();
    let result = call(&mut registry, &mut storage, "fs_list", json!({"path": "."})).await;
    assert!(!result.is_error, "{}", result.output);
}

#[tokio::test]
async fn webfetch_remember_writes_knowledge_observation_visible_in_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = make_registry(dir.path());
    let mut storage = Storage::open_in_memory().unwrap();
    let url = start_http("<html><head><title>Known Page</title></head><body><p>Body text for knowledge.</p></body></html>");
    let fetched = call(&mut registry, &mut storage, "webfetch", json!({
        "url": url, "remember": true, "statement": "Проверенный факт для памяти"
    })).await;
    assert!(!fetched.is_error, "{}", fetched.output);
    let count: i64 = storage.conn.query_row("SELECT COUNT(*) FROM knowledge_observations", [], |row| row.get(0)).unwrap();
    assert_eq!(count, 1);
    let listed = call(&mut registry, &mut storage, "knowledge_lookup", json!({"query": "Проверенный факт"})).await;
    assert!(!listed.is_error, "{}", listed.output);
    assert!(listed.output.contains("Проверенный факт для памяти"), "{}", listed.output);
    assert!(listed.output.contains("Known Page"), "{}", listed.output);
    assert!(listed.output.contains("свежо"), "{}", listed.output);
}
