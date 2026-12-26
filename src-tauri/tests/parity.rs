use harness_tauri_lib::agent::{ensure_paragraph_break, summary_for_call};
use harness_tauri_lib::context::*;
use harness_tauri_lib::llm::ToolCall;
use harness_tauri_lib::prompts::SYSTEM_PROMPT;
use harness_tauri_lib::safety::*;
use harness_tauri_lib::tools::ToolRegistry;
use sha2::{Digest, Sha256};

#[test]
fn system_prompt_is_byte_exact() {
    let bytes = SYSTEM_PROMPT.as_bytes();
    assert_eq!(bytes.len(), 10_926);
    let digest = Sha256::digest(bytes);
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(hex, "c909688359c76834e01f04d3d32b87bf293498ded001ceb2e7b46e95c1566049");
}

#[test]
fn token_estimator_and_budget_match_swift_constants() {
    assert_eq!(tokens_in(""), 0);
    assert_eq!(tokens_in("hello"), 2);
    assert!(tokens_in("Привет, это проверка русского текста") > tokens_in("Privet, eto proverka russkogo teksta"));
    let composer = ContextComposer::default();
    let budget = composer.budget(128_000, 85.0);
    assert_eq!(budget.window, 128_000);
    assert_eq!(budget.output_reserve, 19_200);
    assert_eq!(budget.usable, 108_800);
    assert_eq!(budget.threshold_tokens, 92_480);
    assert_eq!(budget.target_tokens, 70_720);

    let messages = vec![
        ContextMessage::with_tokens(1, "user", "goal", 100),
        ContextMessage::with_tokens(2, "assistant", "a", 100),
        ContextMessage::with_tokens(3, "user", "b", 100),
        ContextMessage::with_tokens(4, "assistant", "middle", 100_000),
        ContextMessage::with_tokens(5, "user", "latest", 100),
    ];
    let plan = composer.plan("system", &messages, 128_000, 85.0, 0, 1.0, 0);
    assert!(plan.did_compact, "over threshold must fold older messages");
    assert!(plan.included.iter().any(|message| message.id == 5), "newest message survives");
    assert!(plan.used_tokens <= budget.target_tokens);
    assert!(plan.is_over_threshold() || plan.used_tokens <= budget.threshold_tokens);
}

#[test]
fn safety_helpers_match_contracts() {
    assert!(UntrustedContent::is_untrusted("webfetch"));
    assert!(UntrustedContent::is_untrusted("mcp__bxmcp__search"));
    assert!(!UntrustedContent::is_untrusted("fs_read"));
    let wrapped = UntrustedContent::wrap("body", "web\"fetch");
    assert!(wrapped.starts_with("<untrusted_tool_result source=\"webfetch\">"));
    assert!(wrapped.ends_with("</untrusted_tool_result>"));
    assert_eq!(UntrustedContent::without_untrusted(&format!("до {wrapped} после")).trim(), "до  после");
    assert!(TruncationGuard::is_placeholder("[СЛУЖЕБНАЯ ПОМЕТКА: ...]"));
    assert!(TruncationGuard::is_placeholder("[обрезано: 10 строк]"));
    assert!(!TruncationGuard::is_placeholder("обычный текст"));
    assert!(TrustCheck::verify("Привет,  мир", "сказал: привет, мир!"));
    assert!(!TrustCheck::verify("выдуманная цитата", "такого не было"));

    let mut guard = LoopGuard::new(3, 24, 5, 20);
    assert!(!guard.record("call".into(), "progress".into()));
    assert!(!guard.record("call".into(), "progress".into()));
    assert!(guard.record("call".into(), "progress".into()), "third identical iteration stops");
    assert!(irreversible_refusal("bash", r#"{"command":"mkfs.ext4 /dev/sda"}"#).is_some());
    assert!(irreversible_refusal("bash", r#"{"command":"ls -la"}"#).is_none());
}

#[test]
fn agent_steps_are_separated_by_blank_line() {
    let mut first = "Проверяю доступность.".to_string();
    ensure_paragraph_break(&mut first);
    assert_eq!(first, "Проверяю доступность.\n\n");
    ensure_paragraph_break(&mut first);
    assert_eq!(first, "Проверяю доступность.\n\n", "existing break is kept");
    let mut single = "строка\n".to_string();
    ensure_paragraph_break(&mut single);
    assert_eq!(single, "строка\n\n");
    let mut empty = String::new();
    ensure_paragraph_break(&mut empty);
    assert!(empty.is_empty());
    let mut next = format!("{first}Wi-Fi не ассоциирован");
    assert_eq!(next, "Проверяю доступность.\n\nWi-Fi не ассоциирован");
    next.push_str(" — проверка.");
    assert!(next.contains("\n\nWi-Fi"));
}

#[test]
fn tool_summaries_name_the_real_command_path_or_query() {
    let call = |name: &str, arguments: &str| ToolCall { id: "c".into(), name: name.into(), arguments: arguments.into() };
    assert_eq!(
        summary_for_call(&call("bash", r#"{"command":"git status --short"}"#)),
        "git status --short"
    );
    assert_eq!(
        summary_for_call(&call("fs_read", r#"{"path":"src/main.ts"}"#)),
        "src/main.ts"
    );
    assert_eq!(
        summary_for_call(&call("websearch", r#"{"query":"tauri 2 windows"}"#)),
        "tauri 2 windows"
    );
    assert_eq!(
        summary_for_call(&call("memory_add", r#"{"text":"Проект собирается через pnpm"}"#)),
        "Проект собирается через pnpm"
    );
    assert_eq!(
        summary_for_call(&call("process", r#"{"action":"run","command":"cargo test"}"#)),
        "run: cargo test"
    );
    assert_eq!(summary_for_call(&call("bash", r#"{"command":"  echo   one\n two  "}"#)), "echo one two");
}

#[test]
fn tool_catalog_is_complete_and_schemas_are_exact_json() {
    let registry = ToolRegistry::new(std::env::temp_dir(), std::env::temp_dir());
    assert_eq!(ToolRegistry::exposure_counts(), (14, 10, 64));
    assert_eq!(registry.schemas().len(), 24);
    let schemas = ToolRegistry::all_schemas();
    assert_eq!(schemas.len(), 88);
    let fs_read = schemas.iter().find(|schema| schema.name == "fs_read").unwrap();
    assert_eq!(fs_read.parameters["required"], serde_json::json!(["path"]));
    assert_eq!(fs_read.parameters["properties"]["limit"]["type"], "integer");
    let memory_add = schemas.iter().find(|schema| schema.name == "memory_add").unwrap();
    assert_eq!(memory_add.parameters["required"], serde_json::json!(["text"]));
    // Every schema parses and has object type; no empty descriptions.
    for schema in schemas {
        assert_eq!(schema.parameters["type"], "object", "{}", schema.name);
        assert!(!schema.description.is_empty(), "{}", schema.name);
    }
}
