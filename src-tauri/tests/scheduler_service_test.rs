use harness_tauri_lib::scheduler::{
    INTERRUPTED_RESULT, MEMORY_REPORT_PROMPT, Recovery, RUNNING_STALE_SECONDS, SchedulerService,
};
use harness_tauri_lib::storage::repo::{Schedule, ScheduleInput};
use harness_tauri_lib::storage::{
    iso8601_from_epoch, now_epoch_seconds, parse_iso8601, Storage,
};
use harness_tauri_lib::tools::ToolRegistry;
use harness_tauri_lib::llm::ToolCall;
use rusqlite::params;
use serde_json::json;

fn at_offset(minutes: i64) -> String {
    iso8601_from_epoch(now_epoch_seconds() + minutes * 60)
}

fn input(title: &str, prompt: &str, interval_minutes: i64, fires_at: Option<String>) -> ScheduleInput {
    ScheduleInput {
        title: title.into(),
        prompt: prompt.into(),
        interval_minutes,
        next_run_at: String::new(),
        fires_at,
        kind: "action".into(),
        workspace: None,
        missed_policy: "skip".into(),
    }
}

fn force_due(storage: &Storage, task: &Schedule, when: &str) {
    storage
        .conn
        .execute(
            "UPDATE schedules SET next_run_at = ?1, fires_at = ?1 WHERE id = ?2",
            params![when, task.id],
        )
        .unwrap();
}

fn due_one_shot(storage: &Storage, minutes_late: i64, kind: &str, workspace: Option<&str>) -> Schedule {
    let task = SchedulerService::add(
        storage,
        ScheduleInput {
            title: "Сходить в банк".into(),
            prompt: "Напомни сходить в банк".into(),
            interval_minutes: 0,
            next_run_at: String::new(),
            fires_at: Some(at_offset(60)),
            kind: kind.into(),
            workspace: workspace.map(str::to_string),
            missed_policy: "skip".into(),
        },
    )
    .unwrap();
    force_due(storage, &task, &at_offset(-minutes_late));
    storage.get_schedule(task.id).unwrap().unwrap()
}

fn insert_occurrence(
    storage: &Storage,
    id: &str,
    schedule_id: i64,
    status: &str,
    claimed_at: Option<&str>,
    finished_at: Option<&str>,
    result: Option<&str>,
) {
    storage
        .conn
        .execute(
            "INSERT INTO schedule_occurrences (id, schedule_id, due_at, status, kind, title,
                prompt, workspace, task_id, result, claimed_at, finished_at)
             VALUES (?1, ?2, ?3, ?4, 'action', 't', 'p', NULL, NULL, ?5, ?6, ?7)",
            params![id, schedule_id, id, status, result, claimed_at, finished_at],
        )
        .unwrap();
}

fn insert_task_row(
    storage: &Storage,
    id: &str,
    status: &str,
    updated_at: &str,
    evidence: Option<&str>,
) {
    storage
        .conn
        .execute(
            "INSERT INTO tasks (id, goal, workspace, status, evidence, created_at, updated_at)
             VALUES (?1, 'goal', '/tmp', ?2, ?3, ?4, ?4)",
            params![id, status, evidence, updated_at],
        )
        .unwrap();
}

fn occurrence_by_id(storage: &Storage, id: &str) -> harness_tauri_lib::storage::repo::ScheduleOccurrence {
    SchedulerService::occurrences(storage, None, 50)
        .unwrap()
        .into_iter()
        .find(|item| item.id == id)
        .unwrap()
}

#[test]
fn bootstrap_closes_running_occurrence_and_task() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = at_offset(0);
    insert_occurrence(&storage, "occ-1", 13, "running", Some(&now), None, None);
    insert_task_row(&storage, "task-1", "running", &now, None);

    let recovery = SchedulerService::bootstrap(&mut storage).unwrap();
    assert_eq!(recovery, Recovery { occurrences: 1, tasks: 1 });

    let occurrence = occurrence_by_id(&storage, "occ-1");
    assert_eq!(occurrence.status, "failed");
    assert_eq!(occurrence.result.as_deref(), Some(INTERRUPTED_RESULT));
    assert!(occurrence.finished_at.is_some());

    let task = storage.get_task("task-1").unwrap().unwrap();
    assert_eq!(task.status, "failed");
    assert_eq!(task.evidence.as_deref(), Some(INTERRUPTED_RESULT));
}

#[test]
fn bootstrap_preserves_existing_finished_at() {
    let mut storage = Storage::open_in_memory().unwrap();
    let finished = "2026-12-15T10:00:00Z";
    insert_occurrence(
        &storage,
        "occ-old",
        1,
        "running",
        Some("2026-12-15T09:00:00Z"),
        Some(finished),
        None,
    );

    let recovery = SchedulerService::bootstrap(&mut storage).unwrap();
    assert_eq!(recovery.occurrences, 1);
    let occurrence = occurrence_by_id(&storage, "occ-old");
    assert_eq!(occurrence.status, "failed");
    assert_eq!(occurrence.finished_at.as_deref(), Some(finished));
    assert_eq!(occurrence.result.as_deref(), Some(INTERRUPTED_RESULT));
}

#[test]
fn bootstrap_is_idempotent_and_touches_only_running_rows() {
    let mut storage = Storage::open_in_memory().unwrap();
    let now = at_offset(0);
    insert_occurrence(&storage, "run-occ", 1, "running", Some(&now), None, None);
    insert_task_row(&storage, "run-task", "running", &now, None);
    for status in ["succeeded", "failed", "enqueued", "missed"] {
        insert_occurrence(
            &storage,
            &format!("keep-{status}"),
            2,
            status,
            Some(&now),
            None,
            Some("mark"),
        );
    }
    insert_task_row(&storage, "keep-completed", "completed", &now, Some("done"));
    insert_task_row(&storage, "keep-failed", "failed", &now, Some("boom"));

    let first = SchedulerService::bootstrap(&mut storage).unwrap();
    assert_eq!(first, Recovery { occurrences: 1, tasks: 1 });
    let second = SchedulerService::bootstrap(&mut storage).unwrap();
    assert_eq!(second, Recovery::default(), "second bootstrap changes nothing");

    let occurrences = SchedulerService::occurrences(&storage, None, 50).unwrap();
    assert_eq!(occurrences.len(), 5);
    for occurrence in &occurrences {
        if let Some(status) = occurrence.id.strip_prefix("keep-") {
            assert_eq!(occurrence.status, status);
            assert_eq!(occurrence.result.as_deref(), Some("mark"));
            assert_eq!(occurrence.finished_at, None);
        } else {
            assert_eq!(occurrence.id, "run-occ");
            assert_eq!(occurrence.status, "failed");
        }
    }
    assert_eq!(
        storage.get_task("run-task").unwrap().unwrap().status,
        "failed"
    );
    assert_eq!(
        storage.get_task("keep-completed").unwrap().unwrap().status,
        "completed"
    );
    assert_eq!(
        storage.get_task("keep-failed").unwrap().unwrap().status,
        "failed"
    );
    let failed = storage.get_task("keep-failed").unwrap().unwrap();
    assert_eq!(failed.evidence.as_deref(), Some("boom"));
}

#[test]
fn bootstrap_keeps_schedule_clock_and_one_shot_does_not_refire() {
    let mut storage = Storage::open_in_memory().unwrap();
    let interval = SchedulerService::add(&storage, input("hourly", "p", 60, None)).unwrap();
    force_due(&storage, &interval, &at_offset(-1));
    let phase = SchedulerService::tick_phase(&mut storage, &at_offset(0)).unwrap();
    assert_eq!(phase.occurrences.len(), 1);
    let after_tick = storage.get_schedule(interval.id).unwrap().unwrap();
    assert_eq!(after_tick.last_result.as_deref(), Some("enqueued"));

    let recovery = SchedulerService::bootstrap(&mut storage).unwrap();
    assert_eq!(recovery.occurrences, 1);
    let after = storage.get_schedule(interval.id).unwrap().unwrap();
    assert!(after.enabled, "bootstrap must not disable recurring schedule");
    assert_eq!(after.next_run_at, after_tick.next_run_at);
    assert_eq!(after.last_result.as_deref(), Some("interrupted"));
    assert_eq!(
        occurrence_by_id(&storage, &phase.occurrences[0].id).status,
        "failed"
    );

    let one_shot = due_one_shot(&storage, 1, "action", None);
    let phase = SchedulerService::tick_phase(&mut storage, &at_offset(0)).unwrap();
    let occurrence = phase
        .occurrences
        .iter()
        .find(|item| item.schedule_id == one_shot.id)
        .unwrap()
        .clone();
    let before = storage.get_schedule(one_shot.id).unwrap().unwrap();
    assert!(!before.enabled);

    let recovery = SchedulerService::bootstrap(&mut storage).unwrap();
    assert_eq!(recovery.occurrences, 1);
    let after = storage.get_schedule(one_shot.id).unwrap().unwrap();
    assert!(!after.enabled);
    assert_eq!(after.next_run_at, before.next_run_at);
    assert_eq!(after.last_result.as_deref(), Some("interrupted"));
    assert_eq!(
        storage.get_schedule(interval.id).unwrap().unwrap().next_run_at,
        after_tick.next_run_at,
        "recurring schedule keeps its clock"
    );

    let next = SchedulerService::tick_phase(&mut storage, &at_offset(0)).unwrap();
    assert!(
        !next.occurrences.iter().any(|item| item.schedule_id == one_shot.id),
        "interrupted one-shot must not fire again"
    );
    let stored = occurrence_by_id(&storage, &occurrence.id);
    assert_eq!(stored.status, "failed");
    assert_eq!(stored.result.as_deref(), Some(INTERRUPTED_RESULT));
}

#[test]
fn tick_phase_closes_only_stale_running_rows() {
    let mut storage = Storage::open_in_memory().unwrap();
    let stale_minutes = RUNNING_STALE_SECONDS / 60 + 5;
    let old = at_offset(-stale_minutes);
    let fresh = at_offset(-10);
    insert_occurrence(&storage, "old-occ", 1, "running", Some(&old), None, None);
    insert_occurrence(&storage, "fresh-occ", 2, "running", Some(&fresh), None, None);
    insert_task_row(&storage, "old-task", "running", &old, None);
    insert_task_row(&storage, "old-task-with-evidence", "running", &old, Some("частичный вывод"));
    insert_task_row(&storage, "fresh-task", "running", &fresh, None);

    let phase = SchedulerService::tick_phase(&mut storage, &at_offset(0)).unwrap();
    assert!(phase.occurrences.is_empty());

    let old_occ = occurrence_by_id(&storage, "old-occ");
    assert_eq!(old_occ.status, "failed");
    assert_eq!(old_occ.result.as_deref(), Some(INTERRUPTED_RESULT));
    assert!(old_occ.finished_at.is_some());
    let fresh_occ = occurrence_by_id(&storage, "fresh-occ");
    assert_eq!(fresh_occ.status, "running");
    assert_eq!(fresh_occ.result, None);

    let old_task = storage.get_task("old-task").unwrap().unwrap();
    assert_eq!(old_task.status, "failed");
    assert_eq!(old_task.evidence.as_deref(), Some(INTERRUPTED_RESULT));
    let old_with_evidence = storage
        .get_task("old-task-with-evidence")
        .unwrap()
        .unwrap();
    assert_eq!(old_with_evidence.status, "failed");
    assert_eq!(old_with_evidence.evidence.as_deref(), Some("частичный вывод"));
    let fresh_task = storage.get_task("fresh-task").unwrap().unwrap();
    assert_eq!(fresh_task.status, "running");
    assert_eq!(fresh_task.evidence, None);

    let second = SchedulerService::recover_stale_running(&mut storage, &at_offset(0)).unwrap();
    assert_eq!(second, Recovery::default(), "stale recovery is idempotent");
}

#[test]
fn memory_report_schedule_is_created_only_once_and_busy_report_stays_due() {
    let mut storage = Storage::open_in_memory().unwrap();
    SchedulerService::ensure_memory_report_schedule(&storage).unwrap();
    SchedulerService::ensure_memory_report_schedule(&storage).unwrap();
    let tasks = SchedulerService::list(&storage).unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].interval_minutes, 1440);
    assert_eq!(tasks[0].prompt, MEMORY_REPORT_PROMPT);

    storage
        .conn
        .execute("UPDATE schedules SET next_run_at = '2000-01-01T00:00:00Z'", [])
        .unwrap();
    let phase = SchedulerService::tick_phase(&mut storage, &at_offset(0)).unwrap();
    assert!(phase.occurrences.is_empty(), "report must not enter the agent");
    assert_eq!(phase.memory_reports.len(), 1);
    assert_eq!(SchedulerService::due(&storage).unwrap().len(), 1, "busy report remains due");
    let phase = SchedulerService::tick_phase(&mut storage, &at_offset(0)).unwrap();
    assert_eq!(phase.memory_reports.len(), 1);
    SchedulerService::mark_run(&storage, &phase.memory_reports[0], "Отчёт сохранён; память не изменена")
        .unwrap();
    assert!(SchedulerService::due(&storage).unwrap().is_empty());
    assert_eq!(
        storage.list_schedules().unwrap()[0].last_result.as_deref(),
        Some("Отчёт сохранён; память не изменена")
    );
}

#[test]
fn add_list_set_enabled_remove_and_interval_next_run_is_relative_to_now() {
    let storage = Storage::open_in_memory().unwrap();
    let before = now_epoch_seconds();
    let task = SchedulerService::add(&storage, input("Проверка сайта", "Проверь example.com", 5, None))
        .unwrap();
    let next = parse_iso8601(&task.next_run_at).unwrap();
    assert!((next - before - 300).abs() <= 2, "next_run_at must be now + interval, not now");
    assert_eq!(SchedulerService::list(&storage).unwrap().len(), 1);
    SchedulerService::set_enabled(&storage, task.id, false).unwrap();
    assert!(!SchedulerService::list(&storage).unwrap()[0].enabled);
    SchedulerService::remove(&storage, task.id).unwrap();
    assert!(SchedulerService::list(&storage).unwrap().is_empty());
}

#[test]
fn due_only_returns_overdue_and_normal_tick_advances_schedule() {
    let mut storage = Storage::open_in_memory().unwrap();
    let task = SchedulerService::add(&storage, input("later", "x", 60, None)).unwrap();
    assert!(SchedulerService::due(&storage).unwrap().is_empty());
    let when = at_offset(-1);
    force_due(&storage, &task, &when);
    assert_eq!(SchedulerService::due(&storage).unwrap().len(), 1);
    let phase = SchedulerService::tick_phase(&mut storage, &when).unwrap();
    assert_eq!(phase.occurrences.len(), 1);
    assert_eq!(phase.occurrences[0].status, "running");
    let advanced = storage.get_schedule(task.id).unwrap().unwrap();
    assert_eq!(advanced.last_result.as_deref(), Some("enqueued"));
    assert_eq!(advanced.last_run_at.as_deref(), Some(when.as_str()));
    assert!(parse_iso8601(&advanced.next_run_at).unwrap() > parse_iso8601(&when).unwrap());
    SchedulerService::finish_occurrence(
        &storage,
        &phase.occurrences[0].id,
        "succeeded",
        Some("task-1"),
        Some("готово"),
    )
    .unwrap();
    let stored = SchedulerService::occurrences(&storage, None, 10).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].status, "succeeded");
    assert_eq!(stored[0].task_id.as_deref(), Some("task-1"));
    assert_eq!(stored[0].result.as_deref(), Some("готово"));
    assert!(stored[0].finished_at.is_some());
    let next = SchedulerService::tick_phase(&mut storage, &at_offset(0)).unwrap();
    assert!(next.occurrences.is_empty());
}

#[test]
fn late_under_ten_minutes_is_enqueued_and_not_missed() {
    let mut storage = Storage::open_in_memory().unwrap();
    let task = due_one_shot(&storage, 5, "action", None);
    let occurrence = SchedulerService::enqueue(&mut storage, &task).unwrap().unwrap();
    assert_eq!(occurrence.status, "enqueued");
    assert!(occurrence.claimed_at.is_some());
    assert!(storage.get_schedule(task.id).unwrap().unwrap().enabled);
    let phase = SchedulerService::tick_phase(&mut storage, &at_offset(0)).unwrap();
    assert_eq!(phase.occurrences.len(), 1);
    assert_eq!(phase.occurrences[0].status, "running");
}

#[test]
fn late_over_ten_minutes_is_missed_and_disables_schedule() {
    let mut storage = Storage::open_in_memory().unwrap();
    let task = due_one_shot(&storage, 20, "action", None);
    let phase = SchedulerService::tick_phase(&mut storage, &at_offset(0)).unwrap();
    assert!(phase.occurrences.is_empty(), "missed one-shot must not run");
    let stored = SchedulerService::occurrences(&storage, Some("missed"), 10).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(
        stored[0].result.as_deref(),
        Some("Пропущено, пока приложение не работало")
    );
    let row = storage.get_schedule(task.id).unwrap().unwrap();
    assert!(!row.enabled);
    assert_eq!(row.last_result.as_deref(), Some("missed"));
    assert!(row.last_run_at.is_some());
    assert!(SchedulerService::due(&storage).unwrap().is_empty());
}

#[test]
fn one_shot_disables_after_firing() {
    let mut storage = Storage::open_in_memory().unwrap();
    let task = due_one_shot(&storage, 1, "action", None);
    let phase = SchedulerService::tick_phase(&mut storage, &at_offset(0)).unwrap();
    assert_eq!(phase.occurrences.len(), 1);
    let row = storage.get_schedule(task.id).unwrap().unwrap();
    assert!(!row.enabled);
    assert_eq!(row.last_result.as_deref(), Some("enqueued"));
    assert!(row.last_run_at.is_some());
    let second = SchedulerService::tick_phase(&mut storage, &at_offset(0)).unwrap();
    assert!(second.occurrences.is_empty(), "fired one-shot must not repeat");
}

#[test]
fn repeated_tick_does_not_duplicate_occurrence_by_unique_key() {
    let mut storage = Storage::open_in_memory().unwrap();
    let task = due_one_shot(&storage, 1, "action", None);
    let first = SchedulerService::enqueue(&mut storage, &task).unwrap();
    let second = SchedulerService::enqueue(&mut storage, &task).unwrap();
    assert!(first.is_some());
    assert!(second.is_none(), "unique (schedule_id, due_at) must ignore duplicate");
    let phase = SchedulerService::tick_phase(&mut storage, &at_offset(0)).unwrap();
    assert_eq!(phase.occurrences.len(), 1);
    let again = SchedulerService::tick_phase(&mut storage, &at_offset(0)).unwrap();
    assert!(again.occurrences.is_empty());
    assert_eq!(SchedulerService::occurrences(&storage, None, 50).unwrap().len(), 1);
}

#[test]
fn failure_during_execution_does_not_block_following_occurrences_or_ticks() {
    let mut storage = Storage::open_in_memory().unwrap();
    let first = due_one_shot(&storage, 1, "action", None);
    let second = due_one_shot(&storage, 1, "action", None);
    let phase = SchedulerService::tick_phase(&mut storage, &at_offset(0)).unwrap();
    assert_eq!(phase.occurrences.len(), 2);
    let first_occ = phase
        .occurrences
        .iter()
        .find(|item| item.schedule_id == first.id)
        .unwrap();
    let second_occ = phase
        .occurrences
        .iter()
        .find(|item| item.schedule_id == second.id)
        .unwrap();
    SchedulerService::finish_occurrence(
        &storage,
        &first_occ.id,
        "failed",
        Some("task-1"),
        Some("boom"),
    )
    .unwrap();
    SchedulerService::finish_occurrence(
        &storage,
        &second_occ.id,
        "succeeded",
        Some("task-2"),
        Some("ok"),
    )
    .unwrap();
    let statuses: Vec<String> = SchedulerService::occurrences(&storage, None, 50)
        .unwrap()
        .into_iter()
        .map(|item| item.status)
        .collect();
    assert!(statuses.contains(&"failed".to_string()));
    assert!(statuses.contains(&"succeeded".to_string()));

    let third = SchedulerService::add(&storage, input("third", "y", 5, None)).unwrap();
    force_due(&storage, &third, &at_offset(-1));
    let next = SchedulerService::tick_phase(&mut storage, &at_offset(0)).unwrap();
    assert_eq!(next.occurrences.len(), 1, "scheduler loop keeps working after a failure");
}

#[test]
fn reminder_kind_and_workspace_travel_with_occurrence() {
    let mut storage = Storage::open_in_memory().unwrap();
    let task = due_one_shot(&storage, 1, "reminder", Some("/tmp/project-a"));
    let occurrence = SchedulerService::enqueue(&mut storage, &task).unwrap().unwrap();
    assert_eq!(occurrence.kind, "reminder");
    assert_eq!(occurrence.workspace.as_deref(), Some("/tmp/project-a"));
    SchedulerService::finish_occurrence(&storage, &occurrence.id, "succeeded", None, Some("доставлено"))
        .unwrap();
    let saved = SchedulerService::occurrences(&storage, None, 10).unwrap();
    assert_eq!(saved[0].result.as_deref(), Some("доставлено"));
}

#[test]
fn one_shot_rejects_a_time_in_the_past() {
    let storage = Storage::open_in_memory().unwrap();
    let err = SchedulerService::add(&storage, input("past", "x", 0, Some(at_offset(-1)))).unwrap_err();
    assert!(err.to_string().contains("прошло"), "{err}");
}

#[test]
fn acceptance_interval_schedule_with_absolute_fires_at_fires_on_time_once() {
    let mut storage = Storage::open_in_memory().unwrap();
    let fire_at = at_offset(2);
    let task = SchedulerService::add(
        &storage,
        input("Напоминание через 2 минуты", "Сделай", 1440, Some(fire_at.clone())),
    )
    .unwrap();
    assert_eq!(task.interval_minutes, 1440);
    assert_eq!(task.fires_at.as_deref(), Some(fire_at.as_str()));
    assert_eq!(task.next_run_at, fire_at);
    assert!(SchedulerService::due(&storage).unwrap().is_empty(), "not due before fires_at");

    let phase = SchedulerService::tick_phase(&mut storage, &fire_at).unwrap();
    assert_eq!(phase.occurrences.len(), 1);
    let advanced = storage.get_schedule(task.id).unwrap().unwrap();
    assert!(advanced.enabled);
    assert_eq!(advanced.last_result.as_deref(), Some("enqueued"));
    assert!(advanced.fires_at.is_none(), "absolute first fire is consumed");
    assert!(parse_iso8601(&advanced.next_run_at).unwrap() > parse_iso8601(&fire_at).unwrap());
    SchedulerService::finish_occurrence(
        &storage,
        &phase.occurrences[0].id,
        "succeeded",
        Some("task-1"),
        Some("готово"),
    )
    .unwrap();
    let saved = SchedulerService::occurrences(&storage, None, 10).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].status, "succeeded");
    assert!(SchedulerService::due(&storage).unwrap().is_empty(), "next fire is a day away");
}

#[tokio::test]
async fn schedule_add_tool_reads_at_and_fires_at_with_metadata_and_list_shows_fields() {
    let mut storage = Storage::open_in_memory().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new(dir.path().to_path_buf(), dir.path().join("data"));
    let when = at_offset(2);
    let call = |arguments: serde_json::Value| ToolCall {
        id: "call-1".into(),
        name: "schedule_add".into(),
        arguments: arguments.to_string(),
    };

    let result = registry.execute(
        &mut storage,
        &call(json!({
            "title": "Отчёт",
            "prompt": "Сделай отчёт",
            "interval_minutes": 1440,
            "at": when,
            "kind": "reminder",
            "workspace": "/tmp/project-a",
            "missed_policy": "catchup"
        })),
    ).await;
    assert!(!result.is_error, "{}", result.output);
    let added = storage.list_schedules().unwrap();
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].interval_minutes, 1440);
    assert_eq!(added[0].fires_at.as_deref(), Some(when.as_str()));
    assert_eq!(added[0].next_run_at, when);
    assert_eq!(added[0].kind, "reminder");
    assert_eq!(added[0].workspace.as_deref(), Some("/tmp/project-a"));
    assert_eq!(added[0].missed_policy, "catchup");

    let result = registry.execute(
        &mut storage,
        &call(json!({
            "title": "Alias",
            "prompt": "p",
            "fires_at": at_offset(3),
            "interval_minutes": 0
        })),
    ).await;
    assert!(!result.is_error, "{}", result.output);
    let result = registry.execute(
        &mut storage,
        &call(json!({
            "title": "Every hour",
            "prompt": "p",
            "interval_minutes": 60
        })),
    ).await;
    assert!(!result.is_error, "{}", result.output);

    let list = registry.execute(
        &mut storage,
        &ToolCall {
            id: "call-2".into(),
            name: "schedule_list".into(),
            arguments: "{}".into(),
        },
    ).await;
    assert!(!list.is_error);
    assert!(list.output.contains("fires_at:"));
    assert!(list.output.contains("missed_policy:"));
    assert!(list.output.contains("enabled:"));
}
