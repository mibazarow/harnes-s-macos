use harness_tauri_lib::llm::ToolCall;
use harness_tauri_lib::storage::{iso8601_from_epoch, now_epoch_seconds, Storage};
use harness_tauri_lib::tools::{ToolRegistry, ToolResult, VERSION_RETENTION_DAYS};
use serde_json::{json, Value};
use std::time::{Duration, SystemTime};

fn make_registry(workspace: &std::path::Path) -> ToolRegistry {
    let mut registry = ToolRegistry::new(workspace.to_path_buf(), workspace.join("data"));
    registry.embedder = None;
    registry
}

async fn call(
    registry: &mut ToolRegistry,
    storage: &mut Storage,
    name: &str,
    args: Value,
) -> ToolResult {
    registry
        .execute(
            storage,
            &ToolCall {
                id: "test-call".into(),
                name: name.into(),
                arguments: args.to_string(),
            },
        )
        .await
}

#[tokio::test]
async fn todowrite_saves_normalized_plan_and_todo_read_returns_summary() {
    let dir = tempfile::tempdir().unwrap();
    let mut storage = Storage::open_in_memory().unwrap();
    let mut registry = make_registry(dir.path());
    let write = call(
        &mut registry,
        &mut storage,
        "todowrite",
        json!({"items": [{"text": "a", "status": "active"}]}),
    )
    .await;
    assert!(!write.is_error, "{}", write.output);
    assert!(write.output.contains("[~] a"), "{}", write.output);
    let read = call(&mut registry, &mut storage, "todo_read", json!({})).await;
    assert!(!read.is_error, "{}", read.output);
    assert_eq!(read.output, "[~] a");
    let payload = storage.get_todo().unwrap().unwrap().payload;
    let saved: Vec<Value> = serde_json::from_str(&payload).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0]["text"], "a");
    assert_eq!(saved[0]["status"], "active");
}

#[tokio::test]
async fn file_mutations_keep_restore_points_and_restore_is_reversible() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    let mut storage = Storage::open_in_memory().unwrap();
    let mut registry = make_registry(workspace);
    let target = workspace.join("note.txt");
    let target_str = target.to_string_lossy().into_owned();

    let created = call(
        &mut registry,
        &mut storage,
        "fs_write",
        json!({"path": target_str, "content": "old\n"}),
    )
    .await;
    assert!(!created.is_error, "{}", created.output);
    assert!(
        storage.list_file_versions(&target_str).unwrap().is_empty(),
        "new file creation must not create a version"
    );

    let overwritten = call(
        &mut registry,
        &mut storage,
        "fs_write",
        json!({"path": target_str, "content": "new1\n"}),
    )
    .await;
    assert!(!overwritten.is_error, "{}", overwritten.output);
    let versions = storage.list_file_versions(&target_str).unwrap();
    assert_eq!(versions.len(), 1);
    let first_snapshot = std::path::PathBuf::from(&versions[0].stored_at);
    assert!(first_snapshot.is_file(), "{}", first_snapshot.display());
    assert_eq!(std::fs::read_to_string(&first_snapshot).unwrap(), "old\n");

    let edited = call(
        &mut registry,
        &mut storage,
        "edit_file",
        json!({"path": target_str, "old_text": "new1", "new_text": "new2"}),
    )
    .await;
    assert!(!edited.is_error, "{}", edited.output);
    assert_eq!(storage.list_file_versions(&target_str).unwrap().len(), 2);

    let patched = call(
        &mut registry,
        &mut storage,
        "apply_patch",
        json!({
            "path": target_str,
            "patch": "--- a/note.txt\n+++ b/note.txt\n@@ -1,1 +1,1 @@\n-new2\n+new3\n"
        }),
    )
    .await;
    assert!(!patched.is_error, "{}", patched.output);
    let versions = storage.list_file_versions(&target_str).unwrap();
    assert_eq!(versions.len(), 3);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "new3\n");

    let listed = call(
        &mut registry,
        &mut storage,
        "file_versions",
        json!({"path": target_str}),
    )
    .await;
    assert!(!listed.is_error, "{}", listed.output);
    assert!(listed.output.contains(&format!("#{}", versions[0].id)), "{}", listed.output);

    let oldest = versions.last().unwrap();
    let restored = call(
        &mut registry,
        &mut storage,
        "restore_version",
        json!({"path": target_str, "version": oldest.stored_at}),
    )
    .await;
    assert!(!restored.is_error, "{}", restored.output);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "old\n");
    assert_eq!(
        storage.list_file_versions(&target_str).unwrap().len(),
        4,
        "restoring snapshots the overwritten file first"
    );

    // A version saved for another path cannot be restored into this one.
    let other = workspace.join("other.txt");
    let other_str = other.to_string_lossy().into_owned();
    call(
        &mut registry,
        &mut storage,
        "fs_write",
        json!({"path": other_str, "content": "one\n"}),
    )
    .await;
    call(
        &mut registry,
        &mut storage,
        "fs_write",
        json!({"path": other_str, "content": "two\n"}),
    )
    .await;
    let other_version = storage.list_file_versions(&other_str).unwrap()[0].stored_at.clone();
    let refused = call(
        &mut registry,
        &mut storage,
        "restore_version",
        json!({"path": target_str, "version": other_version}),
    )
    .await;
    assert!(refused.is_error, "foreign version must be refused");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "old\n");
}

#[tokio::test]
async fn snapshot_failure_cancels_the_file_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    let mut storage = Storage::open_in_memory().unwrap();
    let mut registry = make_registry(workspace);
    let target = workspace.join("keep.txt");
    std::fs::write(&target, "keep").unwrap();
    // A regular file where the versions directory should be makes every snapshot fail.
    std::fs::create_dir_all(workspace.join("data")).unwrap();
    std::fs::write(workspace.join("data").join("versions"), "not a directory").unwrap();
    let target_str = target.to_string_lossy().into_owned();

    let write = call(
        &mut registry,
        &mut storage,
        "fs_write",
        json!({"path": target_str, "content": "changed"}),
    )
    .await;
    assert!(write.is_error, "{}", write.output);
    assert!(write.output.contains("изменение отменено"), "{}", write.output);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");

    let edit = call(
        &mut registry,
        &mut storage,
        "edit_file",
        json!({"path": target_str, "old_text": "keep", "new_text": "changed"}),
    )
    .await;
    assert!(edit.is_error, "{}", edit.output);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
}

fn file_storage(dir: &std::path::Path) -> (Storage, std::path::PathBuf) {
    let data_dir = dir.join("data");
    let db = data_dir.join("database").join("harness.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    (Storage::open(&db).unwrap(), data_dir)
}

fn insert_version(
    storage: &Storage,
    versions: &std::path::Path,
    path: &str,
    content: &str,
    created_at: &str,
) -> (i64, std::path::PathBuf) {
    std::fs::create_dir_all(versions).unwrap();
    storage
        .conn
        .execute(
            "INSERT INTO file_versions (path, stored_at, created_at) VALUES (?1, '', ?2)",
            rusqlite::params![path, created_at],
        )
        .unwrap();
    let id = storage.conn.last_insert_rowid();
    let snapshot = versions.join(format!(
        "{}.v{}",
        harness_tauri_lib::storage::sha256_hex(path.as_bytes()),
        id
    ));
    std::fs::write(&snapshot, content).unwrap();
    storage
        .conn
        .execute(
            "UPDATE file_versions SET stored_at = ?1 WHERE id = ?2",
            rusqlite::params![snapshot.to_string_lossy(), id],
        )
        .unwrap();
    (id, snapshot)
}

#[test]
fn prune_keeps_fresh_and_latest_and_removes_old_files_and_orphans() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, data_dir) = file_storage(dir.path());
    let versions = data_dir.join("versions");
    let old = iso8601_from_epoch(
        now_epoch_seconds() - (VERSION_RETENTION_DAYS + 1) * 86_400,
    );
    let fresh = iso8601_from_epoch(now_epoch_seconds());

    let (old_a, old_a_file) = insert_version(&storage, &versions, "/a", "a-old", &old);
    let (fresh_a, fresh_a_file) = insert_version(&storage, &versions, "/a", "a-new", &fresh);
    // All versions of /b are old: only the newest one must survive.
    let (_old_b1, old_b1_file) = insert_version(&storage, &versions, "/b", "b1", &old);
    let (old_b2, old_b2_file) = insert_version(&storage, &versions, "/b", "b2", &old);
    // A row whose snapshot file is gone (orphan row) is removed.
    let (missing_row, _) = insert_version(&storage, &versions, "/missing", "gone", &fresh);
    std::fs::remove_file(versions.join(format!(
        "{}.v{}",
        harness_tauri_lib::storage::sha256_hex(b"/missing"),
        missing_row
    )))
    .unwrap();
    // A file with no row is removed only once it is old.
    let orphan_old = versions.join("orphan-old");
    let orphan_fresh = versions.join("orphan-fresh");
    std::fs::write(&orphan_old, "x").unwrap();
    std::fs::write(&orphan_fresh, "x").unwrap();
    let old_time =
        SystemTime::now() - Duration::from_secs(((VERSION_RETENTION_DAYS + 1) * 86_400) as u64);
    std::fs::File::options()
        .write(true)
        .open(&orphan_old)
        .unwrap()
        .set_modified(old_time)
        .unwrap();

    let report = storage
        .prune_file_versions(VERSION_RETENTION_DAYS, true)
        .unwrap();
    assert!(report.errors == 0, "{report:?}");
    let remaining: Vec<i64> = storage
        .list_file_versions("/a")
        .unwrap()
        .into_iter()
        .map(|v| v.id)
        .collect();
    assert_eq!(remaining, vec![fresh_a]);
    assert!(!old_a_file.exists());
    assert!(fresh_a_file.exists());
    assert!(fresh_a != old_a);

    let remaining_b: Vec<i64> = storage
        .list_file_versions("/b")
        .unwrap()
        .into_iter()
        .map(|v| v.id)
        .collect();
    assert_eq!(remaining_b, vec![old_b2]);
    assert!(!old_b1_file.exists());
    assert!(old_b2_file.exists());
    assert!(storage.list_file_versions("/missing").unwrap().is_empty());
    assert!(!orphan_old.exists(), "old orphan file is pruned");
    assert!(orphan_fresh.exists(), "fresh orphan file is kept");
}

#[tokio::test]
async fn snapshot_file_prunes_old_versions_of_the_same_path() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    let (mut storage, data_dir) = file_storage(workspace);
    let versions = data_dir.join("versions");
    let target = workspace.join("doc.txt");
    std::fs::write(&target, "old").unwrap();
    let target_str = target.to_string_lossy().into_owned();
    let old = iso8601_from_epoch(
        now_epoch_seconds() - (VERSION_RETENTION_DAYS + 1) * 86_400,
    );
    let (old_id, old_file) = insert_version(&storage, &versions, &target_str, "very-old", &old);
    let mut registry = make_registry(workspace);

    let first = call(
        &mut registry,
        &mut storage,
        "fs_write",
        json!({"path": target_str, "content": "old"}),
    )
    .await;
    assert!(!first.is_error, "{}", first.output);
    let versions_left = storage.list_file_versions(&target_str).unwrap();
    assert_eq!(versions_left.len(), 1);
    assert_ne!(versions_left[0].id, old_id);
    assert!(versions_left[0].content_hash.is_some());
    let first_id = versions_left[0].id;
    assert!(!old_file.exists());

    // Writing the same content again does not create a duplicate snapshot.
    let second = call(
        &mut registry,
        &mut storage,
        "fs_write",
        json!({"path": target_str, "content": "old"}),
    )
    .await;
    assert!(!second.is_error, "{}", second.output);
    let versions_left = storage.list_file_versions(&target_str).unwrap();
    assert_eq!(versions_left.len(), 1);
    assert_eq!(versions_left[0].id, first_id);
}
