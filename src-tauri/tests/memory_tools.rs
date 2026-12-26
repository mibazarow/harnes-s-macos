use harness_tauri_lib::llm::ToolCall;
use harness_tauri_lib::memory::{MemoryService, SearchFilter};
use harness_tauri_lib::storage::repo::MemoryInput;
use harness_tauri_lib::storage::{now_iso8601, Storage};
use harness_tauri_lib::tools::{ToolRegistry, ToolResult};
use rusqlite::params;
use serde_json::{json, Value};

fn setup() -> (tempfile::TempDir, ToolRegistry, Storage) {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new(dir.path().to_path_buf(), dir.path().join("data"));
    registry.embedder = None;
    let storage = Storage::open_in_memory().unwrap();
    (dir, registry, storage)
}

async fn call(registry: &mut ToolRegistry, storage: &mut Storage, name: &str, args: Value) -> ToolResult {
    registry.execute(storage, &ToolCall {
        id: "call-1".into(),
        name: name.into(),
        arguments: args.to_string(),
    }).await
}

fn insert_memory_vector(storage: &Storage, id: i64) {
    storage.conn.execute(
        "INSERT INTO embeddings (ref_kind, ref_id, model, dim, vector, text_hash, updated_at)
         VALUES ('memory', ?1, 'embeddinggemma-2', 1, ?2, NULL, ?3)",
        params![id.to_string(), vec![0u8; 4], now_iso8601()],
    ).unwrap();
}

fn memory_vector_count(storage: &Storage, id: i64) -> i64 {
    storage.conn.query_row(
        "SELECT COUNT(*) FROM embeddings WHERE ref_kind = 'memory' AND ref_id = ?1",
        [id.to_string()],
        |row| row.get(0),
    ).unwrap()
}

#[tokio::test]
async fn memory_add_without_supersedes_keeps_old_behavior() {
    let (_dir, mut registry, mut storage) = setup();
    let first = storage.add_memory(MemoryInput::new("Старый независимый факт")).unwrap();
    let result = call(&mut registry, &mut storage, "memory_add", json!({"text": "Новый независимый факт"})).await;
    assert!(!result.is_error, "{}", result.output);
    assert!(result.output.contains("память #"));
    let active = storage.list_memories(false).unwrap();
    assert_eq!(active.len(), 2);
    assert!(active.iter().any(|item| item.id == first.id));
    assert!(active.iter().any(|item| item.content == "Новый независимый факт"));
}

#[tokio::test]
async fn memory_add_supersedes_single_id_and_removes_old_vector() {
    let (_dir, mut registry, mut storage) = setup();
    let old = storage.add_memory(MemoryInput::new("Проект собирается через make")).unwrap();
    insert_memory_vector(&storage, old.id);
    let result = call(&mut registry, &mut storage, "memory_add", json!({
        "text": "Проект собирается через pnpm tauri build",
        "supersedes_id": old.id
    })).await;
    assert!(!result.is_error, "{}", result.output);
    let active = storage.list_memories(false).unwrap();
    assert_eq!(active.len(), 1);
    let new = &active[0];
    assert_ne!(new.id, old.id);
    assert_eq!(new.content, "Проект собирается через pnpm tauri build");
    assert_eq!(new.supersedes_id, Some(old.id));
    assert!(result.output.contains(&format!("#{}", new.id)));
    assert!(result.output.contains(&format!("#{}", old.id)));
    let archived = storage.get_memory(old.id).unwrap().unwrap();
    assert!(archived.archived);
    assert!(archived.valid_to.is_some());
    assert_eq!(archived.content, "Проект собирается через make");
    assert_eq!(memory_vector_count(&storage, old.id), 0);
    let history = storage.list_memories(true).unwrap();
    assert_eq!(history.len(), 2, "old row stays readable via history");
}

#[tokio::test]
async fn memory_add_supersedes_array_merges_sources_into_new_record() {
    let (_dir, mut registry, mut storage) = setup();
    let first = storage.add_memory(MemoryInput::new("Старый факт про сборку")).unwrap();
    let second = storage.add_memory(MemoryInput::new("Старый факт про тесты")).unwrap();
    insert_memory_vector(&storage, first.id);
    insert_memory_vector(&storage, second.id);
    let result = call(&mut registry, &mut storage, "memory_add", json!({
        "text": "Проект собирается через pnpm, тесты через cargo test",
        "kind": "fact",
        "supersedes_id": [second.id, first.id]
    })).await;
    assert!(!result.is_error, "{}", result.output);
    let active = storage.list_memories(false).unwrap();
    assert_eq!(active.len(), 1);
    let merged = &active[0];
    assert_eq!(merged.supersedes_id, Some(first.id.min(second.id)));
    for source_id in [first.id, second.id] {
        let old = storage.get_memory(source_id).unwrap().unwrap();
        assert!(old.archived);
        assert!(old.valid_to.is_some());
        assert_eq!(old.merged_into, Some(merged.id));
        assert_eq!(memory_vector_count(&storage, source_id), 0);
        assert!(result.output.contains(&format!("#{source_id}")), "{}", result.output);
    }
    assert_eq!(storage.list_memories(true).unwrap().len(), 3);
    assert!(result.output.contains(&format!("#{}", merged.id)));
}

#[tokio::test]
async fn memory_forget_by_numeric_query_and_id_removes_record() {
    let (_dir, mut registry, mut storage) = setup();
    let first = storage.add_memory(MemoryInput::new("Удалить по строковому id")).unwrap();
    let second = storage.add_memory(MemoryInput::new("Удалить по числовому query")).unwrap();
    insert_memory_vector(&storage, first.id);

    let result = call(&mut registry, &mut storage, "memory_forget", json!({"query": first.id.to_string()})).await;
    assert!(!result.is_error, "{}", result.output);
    assert!(storage.get_memory(first.id).unwrap().is_none());
    assert!(result.output.contains(&format!("#{}", first.id)));
    assert_eq!(memory_vector_count(&storage, first.id), 0);
    assert_eq!(storage.table_rows("memory_tombstones").unwrap(), 1);

    let result = call(&mut registry, &mut storage, "memory_forget", json!({"query": second.id})).await;
    assert!(!result.is_error, "{}", result.output);
    assert!(storage.get_memory(second.id).unwrap().is_none());
    assert_eq!(storage.list_memories(true).unwrap().len(), 0);
}

#[tokio::test]
async fn memory_forget_preview_does_not_mutate() {
    let (_dir, mut registry, mut storage) = setup();
    let item = storage.add_memory(MemoryInput::new("Важный факт для предпросмотра")).unwrap();
    insert_memory_vector(&storage, item.id);
    let result = call(&mut registry, &mut storage, "memory_forget", json!({
        "query": item.id,
        "mode": "forget",
        "preview": true
    })).await;
    assert!(!result.is_error, "{}", result.output);
    assert!(result.output.contains(&format!("#{}", item.id)));
    assert!(result.output.contains("Важный факт для предпросмотра"));
    assert!(result.output.contains("Ничего не изменено"));
    let still = storage.get_memory(item.id).unwrap().unwrap();
    assert!(!still.archived);
    assert_eq!(storage.table_rows("memory_tombstones").unwrap(), 0);
    assert_eq!(memory_vector_count(&storage, item.id), 1);
    assert_eq!(storage.list_memories(false).unwrap().len(), 1);
}

#[tokio::test]
async fn memory_forget_avoid_hides_without_deleting_history() {
    let (_dir, mut registry, mut storage) = setup();
    let item = storage.add_memory(MemoryInput::new("Факт, который не надо использовать")).unwrap();
    insert_memory_vector(&storage, item.id);
    let result = call(&mut registry, &mut storage, "memory_forget", json!({
        "query": format!("#{}", item.id),
        "mode": "avoid"
    })).await;
    assert!(!result.is_error, "{}", result.output);
    assert!(result.output.contains("остались в истории"));
    let hidden = storage.get_memory(item.id).unwrap().unwrap();
    assert!(hidden.archived);
    assert_eq!(hidden.trust, "stale");
    assert_eq!(memory_vector_count(&storage, item.id), 0);
    assert_eq!(storage.table_rows("memory_tombstones").unwrap(), 0);
    assert!(storage.list_memories(false).unwrap().is_empty());
    assert_eq!(storage.list_memories(true).unwrap().len(), 1);
}

#[tokio::test]
async fn memory_forget_text_query_keeps_previous_behavior() {
    let (_dir, mut registry, mut storage) = setup();
    let first = storage.add_memory(MemoryInput::new("Проект использует SQLite")).unwrap();
    let second = storage.add_memory(MemoryInput::new("Проект использует Tauri")).unwrap();
    let unrelated = storage.add_memory(MemoryInput::new("Погода в Москве")).unwrap();
    let result = call(&mut registry, &mut storage, "memory_forget", json!({"query": "Проект использует"})).await;
    assert!(!result.is_error, "{}", result.output);
    assert!(storage.get_memory(first.id).unwrap().is_none());
    assert!(storage.get_memory(second.id).unwrap().is_none());
    assert!(storage.get_memory(unrelated.id).unwrap().is_some());
    assert!(result.output.contains(&format!("#{}", first.id)));
    assert!(result.output.contains(&format!("#{}", second.id)));
    let _ = MemoryService::search_fts(&storage, "SQLite", 10, &SearchFilter::default()).unwrap();
}
