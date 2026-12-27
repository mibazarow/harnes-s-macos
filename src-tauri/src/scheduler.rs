//! Scheduled tasks ported from `Services/SchedulerService.swift`.
//! No cron parsing: durable 30-second ticks, atomic occurrence claims and
//! one-shot/interval scheduling over the shared SQLite schema.

use crate::storage::repo::{Schedule, ScheduleInput, ScheduleOccurrence};
use crate::storage::{
    iso8601_from_epoch, now_epoch_seconds, now_iso8601, parse_iso8601, Result, Storage,
    StorageError,
};
use rusqlite::params;

pub const TICK_SECONDS: u64 = 30;
pub const MEMORY_REPORT_PROMPT: &str = "harness:memory-report";
pub const MISSED_RESULT: &str = "Пропущено, пока приложение не работало";
pub const MISSED_GRACE_SECONDS: i64 = 10 * 60;
/// Running rows older than this are considered orphaned even while the process is alive.
pub const RUNNING_STALE_SECONDS: i64 = 60 * 60;
pub const INTERRUPTED_RESULT: &str = "Прервано: приложение закрылось во время выполнения";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Recovery {
    pub occurrences: usize,
    pub tasks: usize,
}

#[derive(Debug, Default)]
pub struct TickPhase {
    /// Occurrences claimed or freshly enqueued, ready to execute.
    pub occurrences: Vec<ScheduleOccurrence>,
    /// Due memory-report schedules; caller runs the report and marks the run.
    pub memory_reports: Vec<Schedule>,
}

pub struct SchedulerService;

impl SchedulerService {
    /// Closes rows left in `running` by a crashed or killed process. Called once
    /// on startup before the first tick, so every running row is an orphan.
    pub fn bootstrap(storage: &mut Storage) -> Result<Recovery> {
        let now = now_iso8601();
        let recovery = recover_running(storage, &now, None)?;
        if recovery.occurrences > 0 || recovery.tasks > 0 {
            eprintln!(
                "scheduler bootstrap: закрыто прерванных срабатываний: {}, задач: {}",
                recovery.occurrences, recovery.tasks
            );
        }
        Ok(recovery)
    }

    /// Closes `running` rows that have been stuck longer than `RUNNING_STALE_SECONDS`.
    pub fn recover_stale_running(storage: &mut Storage, now: &str) -> Result<Recovery> {
        let now_epoch = parse_iso8601(now).unwrap_or_else(now_epoch_seconds);
        let cutoff = now_epoch - RUNNING_STALE_SECONDS;
        let recovery = recover_running(storage, now, Some(cutoff))?;
        if recovery.occurrences > 0 || recovery.tasks > 0 {
            eprintln!(
                "scheduler recovery: закрыто зависших срабатываний: {}, задач: {}",
                recovery.occurrences, recovery.tasks
            );
        }
        Ok(recovery)
    }

    pub fn list(storage: &Storage) -> Result<Vec<Schedule>> {
        storage.list_schedules()
    }

    pub fn add(storage: &Storage, input: ScheduleInput) -> Result<Schedule> {
        let now = now_iso8601();
        let now_epoch = parse_iso8601(&now).unwrap_or_else(now_epoch_seconds);
        let raw_fires = input
            .fires_at
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let fires_at = match raw_fires {
            Some(raw) => {
                let epoch = parse_iso8601(raw)
                    .ok_or_else(|| StorageError::Invalid(format!("некорректное время запуска: {raw}")))?;
                if epoch <= now_epoch {
                    return Err(StorageError::Invalid(format!(
                        "Время запуска уже прошло: {}",
                        iso8601_from_epoch(epoch)
                    )));
                }
                Some(iso8601_from_epoch(epoch))
            }
            None => None,
        };
        let (interval_minutes, next_run_at) = if let Some(at) = &fires_at {
            (input.interval_minutes.max(0), at.clone())
        } else {
            let minutes = input.interval_minutes.max(1);
            (minutes, iso8601_from_epoch(now_epoch + minutes * 60))
        };
        let kind = if input.kind.trim().is_empty() { "action".to_string() } else { input.kind };
        let missed_policy = if input.missed_policy.trim().is_empty() {
            "skip".to_string()
        } else {
            input.missed_policy
        };
        let workspace = input.workspace.filter(|value| !value.trim().is_empty());
        storage.add_schedule_full(ScheduleInput {
            title: input.title,
            prompt: input.prompt,
            interval_minutes,
            next_run_at,
            fires_at,
            kind,
            workspace,
            missed_policy,
        })
    }

    pub fn ensure_memory_report_schedule(storage: &Storage) -> Result<Option<Schedule>> {
        if storage
            .list_schedules()?
            .iter()
            .any(|task| task.prompt == MEMORY_REPORT_PROMPT)
        {
            return Ok(None);
        }
        let schedule = Self::add(
            storage,
            ScheduleInput {
                title: "Ежедневный отчёт памяти".into(),
                prompt: MEMORY_REPORT_PROMPT.into(),
                interval_minutes: 1440,
                next_run_at: String::new(),
                fires_at: None,
                kind: "action".into(),
                workspace: None,
                missed_policy: "skip".into(),
            },
        )?;
        Ok(Some(schedule))
    }

    pub fn remove(storage: &Storage, id: i64) -> Result<()> {
        storage.remove_schedule(id)
    }

    pub fn set_enabled(storage: &Storage, id: i64, enabled: bool) -> Result<()> {
        storage.set_schedule_enabled(id, enabled)
    }

    pub fn due(storage: &Storage) -> Result<Vec<Schedule>> {
        storage.due_schedules(&now_iso8601())
    }

    pub fn enqueue(storage: &mut Storage, task: &Schedule) -> Result<Option<ScheduleOccurrence>> {
        let now = now_iso8601();
        storage.enqueue_schedule_occurrence(task, &now)
    }

    pub fn claim_enqueued(storage: &mut Storage) -> Result<Vec<ScheduleOccurrence>> {
        let now = now_iso8601();
        storage.claim_enqueued_occurrences(&now, 5)
    }

    pub fn tick_phase(storage: &mut Storage, now: &str) -> Result<TickPhase> {
        let mut phase = TickPhase::default();
        if let Err(error) = Self::recover_stale_running(storage, now) {
            eprintln!("scheduler recovery: {error}");
        }
        if let Ok(mut pending) = storage.claim_enqueued_occurrences(now, 5) {
            phase.occurrences.append(&mut pending);
        }
        let tasks = storage.due_schedules(now)?;
        for task in tasks {
            if task.prompt == MEMORY_REPORT_PROMPT {
                phase.memory_reports.push(task);
                continue;
            }
            if let Ok(Some(occurrence)) = storage.enqueue_schedule_occurrence(&task, now) {
                if occurrence.status == "missed" {
                    // Already disabled by enqueue; do not schedule the next run.
                    continue;
                }
                let _ = storage.mark_occurrence_running(&occurrence.id, now);
                let mut claimed = occurrence;
                claimed.status = "running".into();
                claimed.claimed_at = Some(now.to_string());
                claimed.finished_at = None;
                phase.occurrences.push(claimed);
            }
            // Mirrors Swift: advance the schedule even when the unique key was
            // already present, so a repeated tick cannot loop on the same due time.
            let _ = storage.schedule_next(&task, now);
        }
        Ok(phase)
    }

    pub fn finish_occurrence(
        storage: &Storage,
        id: &str,
        status: &str,
        task_id: Option<&str>,
        result: Option<&str>,
    ) -> Result<()> {
        storage.finish_occurrence(id, status, task_id, result, &now_iso8601())
    }

    pub fn occurrences(
        storage: &Storage,
        status: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ScheduleOccurrence>> {
        storage.list_occurrences(status, limit)
    }

    /// Memory-report path from Swift `markRun`: one-shot rows are removed after
    /// firing, recurring rows advance without a visible occurrence.
    pub fn mark_run(storage: &Storage, task: &Schedule, result: &str) -> Result<()> {
        let now = now_iso8601();
        if task.is_one_shot() {
            storage.remove_schedule(task.id)?;
            return Ok(());
        }
        let now_epoch = parse_iso8601(&now).unwrap_or_else(now_epoch_seconds);
        let next = iso8601_from_epoch(now_epoch + task.interval_minutes.max(1) * 60);
        let clipped: String = result.chars().take(500).collect();
        storage.conn.execute(
            "UPDATE schedules SET last_run_at = ?1, next_run_at = ?2, last_result = ?3
             WHERE id = ?4",
            params![now, next, clipped, task.id],
        )?;
        Ok(())
    }
}

/// Marks matching `running` occurrences and tasks as failed in one transaction.
/// With `stale_before_epoch = None` every running row is closed (startup);
/// otherwise only rows older than the cutoff are touched (hung-run watchdog).
fn recover_running(
    storage: &mut Storage,
    now: &str,
    stale_before_epoch: Option<i64>,
) -> Result<Recovery> {
    let tx = storage
        .conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

    let occurrence_rows: Vec<(String, Option<String>, i64)> = {
        let mut stmt = tx.prepare(
            "SELECT id, claimed_at, schedule_id FROM schedule_occurrences
             WHERE status = 'running'",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let interrupted: String = INTERRUPTED_RESULT.chars().take(500).collect();
    let mut occurrences = 0usize;
    let mut closed_schedules: Vec<i64> = Vec::new();
    for (id, claimed_at, schedule_id) in occurrence_rows {
        let stale = match stale_before_epoch {
            None => true,
            Some(cutoff) => claimed_at
                .as_deref()
                .and_then(parse_iso8601)
                .is_none_or(|at| at < cutoff),
        };
        if !stale {
            continue;
        }
        let changed = tx.execute(
            "UPDATE schedule_occurrences
             SET status = 'failed', result = ?1,
                 finished_at = COALESCE(finished_at, ?2)
             WHERE id = ?3 AND status = 'running'",
            params![interrupted.as_str(), now, id],
        )?;
        if changed > 0 {
            occurrences += changed;
            if !closed_schedules.contains(&schedule_id) {
                closed_schedules.push(schedule_id);
            }
        }
    }
    for schedule_id in closed_schedules {
        tx.execute(
            "UPDATE schedules SET last_result = 'interrupted'
             WHERE id = ?1 AND last_result = 'enqueued'",
            params![schedule_id],
        )?;
    }

    let task_rows: Vec<(String, String)> = {
        let mut stmt = tx.prepare("SELECT id, updated_at FROM tasks WHERE status = 'running'")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut tasks = 0usize;
    for (id, updated_at) in task_rows {
        let stale = match stale_before_epoch {
            None => true,
            Some(cutoff) => parse_iso8601(&updated_at).is_none_or(|at| at < cutoff),
        };
        if !stale {
            continue;
        }
        let changed = tx.execute(
            "UPDATE tasks
             SET status = 'failed',
                 evidence = COALESCE(evidence, ?1),
                 updated_at = ?2
             WHERE id = ?3 AND status = 'running'",
            params![interrupted.as_str(), now, id],
        )?;
        tasks += changed;
    }
    tx.commit()?;
    Ok(Recovery { occurrences, tasks })
}
