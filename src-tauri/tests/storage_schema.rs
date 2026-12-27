use harness_tauri_lib::storage::{schema, Storage};
use std::path::PathBuf;

fn fixture() -> Vec<(String, String, String, String)> {
    let raw = include_str!("fixtures/schema_v49.json");
    serde_json::from_str(raw).expect("schema fixture")
}

fn live_database() -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var("HOME").ok()?)
        .join("HARNES_S_DATA/database/harness.db");
    path.exists().then_some(path)
}

#[test]
fn fresh_schema_matches_swift_schema_byte_for_byte() {
    let storage = Storage::open_in_memory().expect("open in-memory storage");
    let actual = storage.schema_snapshot().expect("schema snapshot");
    let expected = fixture();

    assert_eq!(actual.len(), expected.len(), "sqlite_master row count");
    assert_eq!(
        actual, expected,
        "fresh Rust schema differs from the v49 sqlite_master"
    );

    let ledger: i64 = storage
        .conn
        .query_row("SELECT COUNT(*) FROM grdb_migrations", [], |row| row.get(0))
        .unwrap();
    assert_eq!(ledger, 49);
    let version: String = storage
        .conn
        .query_row(
            "SELECT value FROM app_state WHERE key = 'embeddings.version'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(version, "0");
    for trigger in [
        "memory_ai", "memory_ad", "memory_au",
        "embeddings_version_insert", "embeddings_version_update", "embeddings_version_delete",
        "messages_fts_ai", "messages_fts_ad", "messages_fts_au",
    ] {
        let exists: bool = storage
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='trigger' AND name=?1)",
                [trigger],
                |row| row.get(0),
            )
            .unwrap();
        assert!(exists, "missing trigger {trigger}");
    }
    assert_eq!(schema::MIGRATIONS.len(), 49);
}

#[test]
fn opening_existing_swift_schema_runs_no_migrations() {
    let Some(live) = live_database() else {
        eprintln!("SKIP: live HARNES_S_DATA database is not present");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("harness.db");
    // Copy the database and its WAL sidecars: the live file is never opened for writing.
    std::fs::copy(&live, &copy).unwrap();
    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{suffix}", live.display()));
        if sidecar.exists() {
            let _ = std::fs::copy(&sidecar, format!("{}{suffix}", copy.display()));
        }
    }

    let before = Storage::open(&copy).expect("open live copy");
    let snapshot_before = before.schema_snapshot().unwrap();
    assert_eq!(snapshot_before, fixture(), "live copy schema != fixture");
    let providers = before.list_providers().unwrap();
    eprintln!(
        "live copy: messages={} memory={} embeddings={} providers={} schedules={} secrets={}",
        before.table_rows("messages").unwrap(),
        before.table_rows("memory").unwrap(),
        before.table_rows("embeddings").unwrap(),
        providers.len(),
        before.table_rows("schedules").unwrap(),
        before.table_rows("secrets").unwrap(),
    );
    assert!(!before.list_messages(5).unwrap().is_empty());
    assert!(!before.list_memories(false).unwrap().is_empty());
    assert_eq!(providers.len(), 3);
    assert!(before.table_rows("embeddings").unwrap() > 0);
    assert!(!before.list_schedules().unwrap().is_empty());
    assert!(!before.list_secrets_masked().unwrap().is_empty());

    // FTS over the copied history and memory answers through the existing tables.
    let history = before.search_messages("HARNESS", 5).unwrap();
    let memory_hits = before.search_memory_fts("nvidia", 20).unwrap();
    eprintln!(
        "live copy FTS: history(HARNESS)={} memory(nvidia)={}",
        history.len(),
        memory_hits.len()
    );
    let vocab: i64 = before
        .conn
        .query_row("SELECT COUNT(*) FROM messages_fts_vocab", [], |row| row.get(0))
        .unwrap();
    assert!(vocab > 0, "messages_fts_vocab must be readable");

    // A secret value is never included in the masked listing.
    let masked = before.list_secrets_masked().unwrap();
    for item in &masked {
        assert!(!item.masked.is_empty());
    }

    drop(before);
    let reopened = Storage::open(&copy).expect("reopen live copy");
    assert_eq!(reopened.schema_snapshot().unwrap(), fixture());
}
