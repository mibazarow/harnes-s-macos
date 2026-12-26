use harness_tauri_lib::storage::repo::*;
use harness_tauri_lib::storage::{now_iso8601, Storage};
use rusqlite::params;

fn storage() -> Storage {
    Storage::open_in_memory().expect("in-memory storage")
}

#[test]
fn app_state_roundtrip() {
    let s = storage();
    assert_eq!(s.get_state("missing").unwrap(), None);
    s.set_state("k", "v1").unwrap();
    assert_eq!(s.get_state("k").unwrap().as_deref(), Some("v1"));
    s.set_state("k", "v2").unwrap();
    assert_eq!(s.get_state("k").unwrap().as_deref(), Some("v2"));
    s.delete_state("k").unwrap();
    assert_eq!(s.get_state("k").unwrap(), None);
}

#[test]
fn providers_crud_default_and_capabilities_invalidation() {
    let mut s = storage();
    let mut first = Provider::new("Local", "http://127.0.0.1:11434/v1");
    first.models_json = Some(r#"["llama3"]"#.into());
    first.default_model = Some("llama3".into());
    first.capabilities_json = Some(r#"{"llama3":{"tools":true}}"#.into());
    let first = s.save_provider(first).unwrap();
    assert!(first.is_default, "first provider becomes default");

    let second = s
        .save_provider(Provider::new("Cloud", "https://api.example.com/v1"))
        .unwrap();
    assert!(!second.is_default);
    assert_eq!(s.list_providers().unwrap().len(), 2);

    s.set_default_provider(&second.id).unwrap();
    let list = s.list_providers().unwrap();
    assert_eq!(list[0].id, second.id);
    assert!(list[0].is_default);

    let mut moved = s.get_provider(&first.id).unwrap().unwrap();
    moved.base_url = "http://127.0.0.1:8080/v1".into();
    let moved = s.save_provider(moved).unwrap();
    assert_eq!(moved.capabilities_json, None, "new endpoint clears probes");

    s.delete_provider(&second.id).unwrap();
    let left = s.list_providers().unwrap();
    assert_eq!(left.len(), 1);
    assert!(left[0].is_default);
}

#[test]
fn messages_crud_and_fts_triggers() {
    let s = storage();
    let first = s
        .add_message(NewMessage {
            role: "user".into(),
            text: "Привет, HARNESS".into(),
            client_id: Some("client-1".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(first.sequence, Some(1));
    assert_eq!(first.status, "complete");
    let second = s
        .add_message(NewMessage {
            role: "assistant".into(),
            text: "Ответ про nvidia".into(),
            reasoning: Some("думал".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(second.sequence, Some(2));
    assert_eq!(s.table_rows("messages").unwrap(), 2);

    let found = s.search_messages("HARNESS", 10).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].id, first.id);
    assert_eq!(s.list_messages(10).unwrap().len(), 2);

    s.delete_message(first.id).unwrap();
    assert!(s.search_messages("HARNESS", 10).unwrap().is_empty());
    assert_eq!(s.table_rows("messages").unwrap(), 1);
}

#[test]
fn messages_paginate_newest_first_with_before_id() {
    let s = storage();
    for index in 1..=70 {
        s.add_message(NewMessage {
            role: if index % 2 == 0 { "assistant".into() } else { "user".into() },
            text: format!("message {index}"),
            ..Default::default()
        }).unwrap();
    }
    let latest = s.list_messages_page(30, None).unwrap();
    assert_eq!(latest.len(), 30);
    assert_eq!(latest.first().unwrap().text, "message 70");
    assert_eq!(latest.last().unwrap().text, "message 41");
    let oldest_id = latest.last().unwrap().id;
    let older = s.list_messages_page(30, Some(oldest_id)).unwrap();
    assert_eq!(older.len(), 30);
    assert_eq!(older.first().unwrap().text, "message 40");
    assert_eq!(older.last().unwrap().text, "message 11");
    let tail = s.list_messages_page(30, Some(older.last().unwrap().id)).unwrap();
    assert_eq!(tail.len(), 10);
    assert_eq!(tail.last().unwrap().text, "message 1");
    assert!(s.list_messages_page(30, Some(tail.last().unwrap().id)).unwrap().is_empty());
}

#[test]
fn memory_lifecycle_dedup_tombstone_supersede_merge_and_fts() {
    let mut s = storage();
    let mut input = MemoryInput::new("Миха работает на Mac");
    input.area = "about".into();
    input.pinned = true;
    let first = s.add_memory(input.clone()).unwrap();
    assert_eq!(first.area, "about");
    assert!(first.pinned);
    assert_eq!(s.add_memory(input).unwrap().id, first.id, "dedup by content_hash");
    assert_eq!(s.table_rows("memory").unwrap(), 1);

    let found = s.search_memory_fts("Mac", 10).unwrap();
    assert_eq!(found.len(), 1);

    let replacement = s
        .supersede_memory(first.id, MemoryInput::new("Миха работает на MacBook"))
        .unwrap();
    assert_eq!(replacement.supersedes_id, Some(first.id));
    let old = s.get_memory(first.id).unwrap().unwrap();
    assert!(old.archived);
    assert!(old.valid_to.is_some());

    let second = s.add_memory(MemoryInput::new("Миха любит кофе")).unwrap();
    s.merge_memories(second.id, replacement.id).unwrap();
    let merged = s.get_memory(second.id).unwrap().unwrap();
    assert_eq!(merged.merged_into, Some(replacement.id));
    assert!(merged.archived);

    s.delete_memory(replacement.id, Some("устарело")).unwrap();
    assert_eq!(s.get_memory(replacement.id).unwrap(), None);
    assert_eq!(s.table_rows("memory_tombstones").unwrap(), 1);
    let err = s
        .add_memory(MemoryInput::new("Миха работает на MacBook"))
        .expect_err("tombstone must block resurrection");
    assert!(err.to_string().contains("tombstone"), "{err}");
    assert_eq!(s.list_memories(false).unwrap().len(), 0);
    assert_eq!(s.list_memories(true).unwrap().len(), 2);

    let mut observed = s.add_memory(MemoryInput::new("Факт с временем")).unwrap();
    observed.content = "Факт с временем (исправлен)".into();
    observed.trust = "confirmed".into();
    observed.meaning_verified = true;
    let updated = s.update_memory(&observed).unwrap();
    assert_eq!(updated.content, "Факт с временем (исправлен)");
    assert!(updated.meaning_verified);
}

#[test]
fn secrets_are_masked_in_listing() {
    let s = storage();
    s.save_secret("github", "ghp_super_secret_value_123", Some("token")).unwrap();
    s.save_secret("short", "abc", None).unwrap();
    s.save_secret("github", "ghp_rotated_value_456", Some("new")).unwrap();
    assert_eq!(s.table_rows("secrets").unwrap(), 2);
    let masked = s.list_secrets_masked().unwrap();
    assert_eq!(masked.len(), 2);
    for item in &masked {
        assert!(!item.masked.contains("ghp_"));
        assert!(!item.masked.contains("abc"));
    }
    assert_eq!(
        s.get_secret("github").unwrap().as_deref(),
        Some("ghp_rotated_value_456")
    );
    s.delete_secret("short").unwrap();
    assert_eq!(s.table_rows("secrets").unwrap(), 1);
}

#[test]
fn schedules_artifacts_versions_trash_crud() {
    let s = storage();
    let next = now_iso8601();
    let sched = s.add_schedule("Память", "Отчёт", 1440, &next).unwrap();
    assert_eq!(sched.kind, "action");
    assert!(sched.enabled);
    assert_eq!(s.list_schedules().unwrap().len(), 1);
    s.remove_schedule(sched.id).unwrap();
    assert!(s.list_schedules().unwrap().is_empty());

    let artifact = Artifact {
        id: "art-1".into(),
        sha256: "deadbeef".into(),
        name: "log.txt".into(),
        mime: "text/plain".into(),
        bytes: 42,
        scope: "user".into(),
        workspace_root: None,
        source: "tool".into(),
        stored_path: "/tmp/art-1".into(),
        created_at: now_iso8601(),
        deleted_at: None,
    };
    let saved = s.add_artifact(artifact).unwrap();
    assert_eq!(s.list_artifacts().unwrap().len(), 1);
    s.soft_delete_artifact(&saved.id).unwrap();
    assert!(s.get_artifact(&saved.id).unwrap().unwrap().deleted_at.is_some());

    let version = s.add_file_version("/tmp/a.txt", "/tmp/a.v1").unwrap();
    assert_eq!(version.path, "/tmp/a.txt");
    let versions = s.list_file_versions("/tmp/a.txt").unwrap();
    assert_eq!(versions.len(), 1);

    let trash_id = s.add_trash("/tmp/a.txt", "/tmp/trash/1").unwrap();
    s.restore_trash(trash_id).unwrap();
    let restored: i64 = s
        .conn
        .query_row("SELECT restored FROM trash WHERE id = ?1", [trash_id], |row| row.get(0))
        .unwrap();
    assert_eq!(restored, 1);
}

#[test]
fn operations_actions_tasks_todos_grants_crud() {
    let mut s = storage();
    let op = s
        .claim_operation("fs_write", "hash", "op-1", Some("/tmp/work"), Some("/tmp/work/a"))
        .unwrap();
    assert_eq!(op.state, "running");
    s.finish_operation(op.id, "succeeded", "done", Some("ok")).unwrap();
    let op = s.get_operation(op.id).unwrap().unwrap();
    assert_eq!(op.state, "succeeded");
    assert!(op.finished_at.is_some());
    assert_eq!(s.list_operations(10).unwrap().len(), 1);

    let mut action = NewAction::tool("sess", "msg", "fs_write");
    action.args_summary = "a.txt".into();
    action.prompt_tokens = 10;
    action.completion_tokens = 5;
    action.kind = "model".into();
    let saved = s.record_action(action).unwrap();
    assert_eq!(saved.tool, "fs_write");
    assert_eq!(s.list_actions(10).unwrap().len(), 1);

    let now = now_iso8601();
    let task = Task {
        id: "task-1".into(),
        goal: "Порт".into(),
        constraints_json: "[]".into(),
        workspace: "/tmp/work".into(),
        status: "active".into(),
        last_step: None,
        waiting_for: None,
        next_step: Some("storage".into()),
        checkpoint: None,
        run_id: None,
        evidence: None,
        created_at: now.clone(),
        updated_at: now.clone(),
        criteria_json: "[]".into(),
    };
    let mut task = s.save_task(task).unwrap();
    task.status = "done".into();
    task.updated_at = now_iso8601();
    let task = s.save_task(task).unwrap();
    assert_eq!(task.status, "done");
    assert_eq!(s.list_tasks().unwrap().len(), 1);

    assert!(s.get_todo().unwrap().is_none());
    s.set_todo(r#"[{"text":"сделать","done":false}]"#).unwrap();
    assert!(s.get_todo().unwrap().unwrap().payload.contains("сделать"));

    let grant = Grant {
        id: 0,
        approval_id: "approval-1".into(),
        task_id: Some("task-1".into()),
        tool: "fs_write".into(),
        action: Some("write".into()),
        target: Some("/tmp/work/a".into()),
        workspace: Some("/tmp/work".into()),
        args_hash: Some("hash".into()),
        scope: "once".into(),
        source: "user".into(),
        created_at: now.clone(),
        expires_at: now,
        used_at: None,
        revoked_at: None,
    };
    let grant = s.add_grant(grant).unwrap();
    assert!(grant.id > 0);
    s.mark_grant_used(grant.id).unwrap();
    s.revoke_grant(grant.id).unwrap();
    let grant = s.get_grant(grant.id).unwrap().unwrap();
    assert!(grant.used_at.is_some());
    assert!(grant.revoked_at.is_some());
    assert_eq!(s.list_grants().unwrap().len(), 1);
}

#[test]
fn embedding_trigger_bumps_version_counter() {
    let s = storage();
    assert_eq!(s.get_state("embeddings.version").unwrap().as_deref(), Some("0"));
    let blob = vec![0u8; 768 * 4];
    s.conn
        .execute(
            "INSERT INTO embeddings (ref_kind, ref_id, model, dim, vector, text_hash, updated_at)
             VALUES ('memory', '1', 'embeddinggemma-2', 768, ?1, 'hash', ?2)",
            params![blob, now_iso8601()],
        )
        .unwrap();
    assert_eq!(s.get_state("embeddings.version").unwrap().as_deref(), Some("1"));
    s.conn
        .execute("DELETE FROM embeddings WHERE ref_id = '1'", [])
        .unwrap();
    assert_eq!(s.get_state("embeddings.version").unwrap().as_deref(), Some("2"));
}
