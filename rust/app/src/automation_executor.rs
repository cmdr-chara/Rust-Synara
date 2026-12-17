//! Automation execution engine, lean slice of upstream AutomationService:
//! a scheduler loop that fires due occurrences and settles run rows from turn
//! state, computing its next wait from the earliest scheduled or deferred due
//! time and waking early for automation stream events. Crash-safety comes from the storage
//! primitives upstream designed: occurrence dedupe via INSERT OR IGNORE on
//! (automation_id, scheduled_for), and the schedule advance is transactional
//! with run creation, so a crash can never duplicate or silently skip an
//! occurrence. Continuation runs reuse the upstream eligibility/deferral
//! helpers, and succeeded heartbeat runs are evaluated by the background
//! completion pass backed by `automation_pending_completion_evaluations`.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{OptionalExtension, params};
use serde_json::{Map, Value, json};
use tokio::sync::{broadcast, mpsc};

use crate::automation::{
    AutomationDefinitionData, DEF_LOAD_COLS, HEARTBEAT_DEFER_RETRY_MS,
    automation_continues_thread, automation_requires_target_thread, continuation_eligibility,
    continuation_thread_id, definition_from_load_row, heartbeat_defer_state,
    heartbeat_thread_run_state, load_definition_data, make_permission_snapshot, parse_iso_ms_opt,
    provider_disabled_reason_with_settings,
};
use crate::orchestration_engine::{open_state_rw, uuid_v4};
use crate::todo::{WsErr, iso_now_ms};

fn err(message: impl Into<String>) -> WsErr {
    WsErr(message.into(), None)
}

fn iso_now() -> String {
    iso_now_ms()
}

fn retry_after_now(now: &str) -> String {
    let now_ms =
        parse_iso_ms_opt(now).unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
    crate::todo::iso_from_ms(now_ms + HEARTBEAT_DEFER_RETRY_MS)
}

const SCHEDULER_LEASE_KEY: &str = "automation-scheduler";
const SCHEDULER_LEASE_TTL_MS: i64 = 120_000;
const SCHEDULER_PASS_LIMIT: usize = 3;

fn scheduler_owner_id() -> String {
    format!("automation-scheduler:{}", std::process::id())
}

fn scheduler_lease_expires_at(now: &str) -> String {
    let now_ms = parse_iso_ms_opt(now).unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
    crate::todo::iso_from_ms(now_ms + SCHEDULER_LEASE_TTL_MS)
}

/// Upstream `tryAcquireSchedulerLease`: acquire the lease, refresh it when
/// this owner still holds it, or reclaim it only after the previous owner's
/// lease has expired.
fn try_acquire_scheduler_lease(
    conn: &rusqlite::Connection,
    owner_id: &str,
    now: &str,
) -> Result<bool, WsErr> {
    let lease_expires_at = scheduler_lease_expires_at(now);
    let changed = conn
        .execute(
            "INSERT INTO automation_scheduler_leases \
               (lease_key, owner_id, acquired_at, heartbeat_at, lease_expires_at) \
             VALUES (?1, ?2, ?3, ?3, ?4) \
             ON CONFLICT (lease_key) DO UPDATE SET \
               owner_id = excluded.owner_id, \
               acquired_at = excluded.acquired_at, \
               heartbeat_at = excluded.heartbeat_at, \
               lease_expires_at = excluded.lease_expires_at \
             WHERE automation_scheduler_leases.owner_id = ?2 \
                OR automation_scheduler_leases.lease_expires_at <= ?3",
            params![SCHEDULER_LEASE_KEY, owner_id, now, lease_expires_at],
        )
        .map_err(|e| err(format!("Failed to acquire automation scheduler lease. {e}")))?;
    Ok(changed == 1)
}

pub fn start() {
    if false {
        return;
    }
    let completion_queue = Arc::new(CompletionEvaluationQueue::new(
        AUTOMATION_COMPLETION_EVALUATION_QUEUE_CAPACITY,
    ));
    for _ in 0..AUTOMATION_COMPLETION_EVALUATION_WORKERS {
        spawn_completion_evaluation_worker(Arc::clone(&completion_queue));
    }
    let initial_queue = Arc::clone(&completion_queue);
    tokio::spawn(async move {
        enqueue_pending_completion_evaluations_pass(&initial_queue);
    });
    let settings_queue = Arc::clone(&completion_queue);
    tokio::spawn(async move {
        let (snapshot, mut changes) = crate::server_settings::subscribe();
        let mut last = settings_without_new_thread_defaults(&snapshot);
        loop {
            let latest = match changes.recv().await {
                Ok(settings) => settings,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    crate::server_settings::current()
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            };
            let comparable = settings_without_new_thread_defaults(&latest);
            if comparable == last {
                continue;
            }
            last = comparable;
            enqueue_pending_completion_evaluations_pass(&settings_queue);
        }
    });
    let interval_ms = scheduler_interval_ms();
    let events = crate::automation::subscribe_events();
    // Capacity one collapses duplicate wakeups: one pending wakeup is enough.
    let (wake_tx, wake_rx) = mpsc::channel::<()>(1);
    tokio::spawn(forward_wakeups(events, wake_tx));
    let pass_queue = Arc::clone(&completion_queue);
    tokio::spawn(async move {
        // Upstream runs a pass immediately, then waits up to the scheduler
        // interval for the earliest scheduled or deferred due time; an
        // automation event can wake the sleep early. The interval is a
        // test-only knob so the parity gate can exercise the full
        // fire -> reconcile cycle in seconds rather than minutes.
        run_scheduler_loop(
            wake_rx,
            move || {
                if let Err(e) = tick(&pass_queue) {
                    eprintln!("automation scheduler tick failed: {}", e.0);
                }
            },
            move || {
                let next_run_at = earliest_next_run_at();
                let now_ms = chrono::Utc::now().timestamp_millis();
                Duration::from_millis(scheduler_delay_ms(
                    interval_ms,
                    next_run_at.as_deref(),
                    now_ms,
                ))
            },
        )
        .await;
    });
}

const SCHEDULER_DEFAULT_INTERVAL_MS: u64 = 60_000;
const SCHEDULER_MIN_DELAY_MS: i64 = 1_000;

async fn forward_wakeups(mut events: broadcast::Receiver<Value>, wake_tx: mpsc::Sender<()>) {
    loop {
        match events.recv().await {
            Ok(event) => {
                if should_wake_scheduler(&event) {
                    let _ = wake_tx.try_send(());
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {
                // Upstream's event stream is unbounded; a bounded broadcast
                // can drop wake events, so treat lag as a conservative wake.
                let _ = wake_tx.try_send(());
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

fn scheduler_interval_ms() -> u64 {
    std::env::var("SYNARA_AUTOMATION_TICK_MS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(SCHEDULER_DEFAULT_INTERVAL_MS)
        .max(1)
}

/// Upstream `shouldWakeScheduler`: definition changes can make an earlier
/// occurrence due, and run upserts carrying a deferred retry or a recorded
/// completion evaluation unblock deferred and completion-gated work.
fn should_wake_scheduler(event: &Value) -> bool {
    match event.get("type").and_then(Value::as_str) {
        Some("definition-upserted") | Some("definition-deleted") => true,
        Some("run-upserted") => {
            let Some(run) = event.get("run") else {
                return false;
            };
            let deferred = run
                .get("deferredUntil")
                .is_some_and(|value| !value.is_null());
            let completion_evaluation = run
                .get("result")
                .and_then(|result| result.get("completionEvaluation"))
                .is_some();
            deferred || completion_evaluation
        }
        _ => false,
    }
}

/// Upstream `nextDelayMs`: cap the delay at the scheduler interval, floor it
/// at one second, and fall back to the interval when the earliest due time is
/// absent or unparseable.
fn scheduler_delay_ms(interval_ms: u64, next_run_at: Option<&str>, now_ms: i64) -> u64 {
    let interval_ms = interval_ms.max(1);
    let Some(next_run_ms) = next_run_at.and_then(parse_iso_ms_opt) else {
        return interval_ms;
    };
    let due_in_ms = next_run_ms
        .saturating_sub(now_ms)
        .max(SCHEDULER_MIN_DELAY_MS) as u64;
    due_in_ms.min(interval_ms)
}

/// Upstream `getEarliestNextRunAt`: the earliest enabled definition's
/// `next_run_at` (heartbeats with a pending deferred run are owned by the
/// deferred scan) combined with pending deferred runs on enabled definitions.
/// Hubs are enabled in all builds upstream, so the repository's
/// `excludeProjectManaged` filter is always off and does not apply here.
fn earliest_next_run_at_on(conn: &rusqlite::Connection) -> Result<Option<String>, WsErr> {
    conn.query_row(
        "SELECT candidates.next_run_at FROM ( \
           SELECT definitions.next_run_at AS next_run_at \
           FROM automation_definitions definitions \
           WHERE definitions.enabled = 1 \
             AND definitions.archived_at IS NULL \
             AND definitions.next_run_at IS NOT NULL \
             AND NOT ( \
               definitions.mode = 'heartbeat' \
               AND EXISTS ( \
                 SELECT 1 FROM automation_runs deferred_runs \
                 WHERE deferred_runs.automation_id = definitions.automation_id \
                   AND deferred_runs.status = 'pending' \
                   AND deferred_runs.deferred_until IS NOT NULL \
               ) \
             ) \
           UNION ALL \
           SELECT runs.deferred_until AS next_run_at \
           FROM automation_runs runs \
           INNER JOIN automation_definitions definitions \
             ON definitions.automation_id = runs.automation_id \
           WHERE runs.status = 'pending' \
             AND runs.deferred_until IS NOT NULL \
             AND definitions.enabled = 1 \
             AND definitions.archived_at IS NULL \
         ) candidates \
         ORDER BY candidates.next_run_at ASC \
         LIMIT 1",
        [],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(|e| err(format!("automation next run scan: {e}")))
}

fn earliest_next_run_at() -> Option<String> {
    let conn = open_state_rw().ok()?;
    earliest_next_run_at_on(&conn).ok().flatten()
}

async fn sleep_or_wake(delay: Duration, wake_rx: &mut mpsc::Receiver<()>) {
    tokio::select! {
        _ = tokio::time::sleep(delay) => {}
        received = wake_rx.recv() => {
            if received.is_none() {
                tokio::time::sleep(delay).await;
            }
        }
    }
}

async fn run_scheduler_loop<F, G>(mut wake_rx: mpsc::Receiver<()>, mut run_pass: F, mut next_delay: G)
where
    F: FnMut(),
    G: FnMut() -> Duration,
{
    loop {
        run_pass();
        let delay = next_delay();
        sleep_or_wake(delay, &mut wake_rx).await;
    }
}

/// Upstream scheduler pass: reconcile active runs first, then run the
/// lease-gated due pass (deferred runs before due definitions). The pass runs
/// synchronously in this single loop, so consecutive passes never overlap.
fn tick(completion_queue: &Arc<CompletionEvaluationQueue>) -> Result<(), WsErr> {
    reconcile_pass()?;
    manual_pass()?;
    let now = iso_now();
    let conn = open_state_rw()?;
    let owner_id = scheduler_owner_id();
    let mut dispatch_job =
        |job: &PendingDispatch| dispatch_run(&job.run_id, &job.automation, &job.scheduled_for, &now);
    run_due_once_on(
        &conn,
        &now,
        &owner_id,
        SCHEDULER_PASS_LIMIT,
        &mut dispatch_job,
    )?;
    drop(conn);
    enqueue_pending_completion_evaluations_pass(completion_queue);
    Ok(())
}

type DueAutomation = AutomationDefinitionData;

fn load_automation_any(
    conn: &rusqlite::Connection,
    automation_id: &str,
) -> Option<AutomationDefinitionData> {
    load_definition_data(conn, automation_id).ok().flatten()
}

/// automation.runNow inserts runs in `pending` state without dispatching;
/// the scheduler owns execution for every trigger type, so pick them up here.
/// Deferred runs carry `deferred_until` and are owned by the due pass.
/// Manual runs are allowed on user-disabled automations (the runNow command
/// only refuses failure-disabled ones), so the definition lookup must not
/// require enabled = 1.
fn manual_pass() -> Result<(), WsErr> {
    let now = iso_now();
    let queued: Vec<(String, String, String)> = {
        let conn = open_state_rw()?;
        let mut stmt = conn
            .prepare(
                "SELECT run_id, automation_id, scheduled_for FROM automation_runs
                 WHERE status = 'pending' AND deferred_until IS NULL LIMIT 50",
            )
            .map_err(|e| err(format!("automation manual scan: {e}")))?;
        stmt.query_map(params![], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| err(format!("automation manual scan: {e}")))?
        .filter_map(|r| r.ok())
        .collect()
    };
    for (run_id, automation_id, scheduled_for) in queued {
        let conn = open_state_rw()?;
        let automation = load_automation_any(&conn, &automation_id);
        drop(conn);
        if let Some(automation) = automation {
            if automation.archived_at.is_some() {
                continue;
            }
            if automation.mode == "heartbeat"
                && automation
                    .target_thread_id
                    .as_deref()
                    .is_none_or(|thread_id| thread_id.is_empty())
            {
                // Continuation modes without a thread can never dispatch; the
                // runNow command already refuses these, so this is only the
                // crash/race backstop.
                continue;
            }
            if let Err(e) = dispatch_run(&run_id, &automation, &scheduled_for, &now) {
                eprintln!("automation manual dispatch failed for {}: {}", run_id, e.0);
            }
        }
    }
    Ok(())
}

fn load_deferred_run(
    conn: &rusqlite::Connection,
    run_id: &str,
) -> Result<Option<(String, String, Option<String>)>, WsErr> {
    conn.query_row(
        "SELECT automation_id, scheduled_for, thread_id \
         FROM automation_runs WHERE run_id = ?1 AND status = 'pending'",
        params![run_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .optional()
    .map_err(|e| err(format!("automation deferred scan: {e}")))
}

fn set_run_deferred(
    conn: &rusqlite::Connection,
    run_id: &str,
    deferred_until: &str,
    now: &str,
) -> Result<(), WsErr> {
    let changed = conn
        .execute(
            "UPDATE automation_runs SET deferred_until = ?2, updated_at = ?3 \
             WHERE run_id = ?1 AND status = 'pending'",
            params![run_id, deferred_until, now],
        )
        .map_err(|e| err(format!("Failed to defer automation run. {e}")))?;
    if changed > 0 {
        crate::automation::publish_run_upserted_for_id(conn, run_id);
    }
    Ok(())
}

fn skipped_result(reason: &str, now: &str) -> Value {
    let summary = reason.trim();
    let summary = if summary.is_empty() {
        Value::Null
    } else {
        json!(summary.chars().take(2_000).collect::<String>())
    };
    json!({
        "outcome": "no-findings",
        "summary": summary,
        "severity": "info",
        "unread": false,
        "archivedAt": now,
    })
}

fn mark_run_skipped(
    conn: &rusqlite::Connection,
    run_id: &str,
    reason: &str,
    now: &str,
) -> Result<(), WsErr> {
    let changed = conn
        .execute(
            "UPDATE automation_runs \
             SET status = 'skipped', error = ?2, finished_at = ?3, updated_at = ?3, \
                 deferred_until = NULL, lease_expires_at = NULL, claimed_by = NULL \
             WHERE run_id = ?1 AND status IN ('pending', 'claimed')",
            params![run_id, reason, now],
        )
        .map_err(|e| err(format!("Failed to skip automation run. {e}")))?;
    if changed > 0 {
        conn.execute(
            "UPDATE automation_runs SET result_json = ?2, updated_at = ?3 WHERE run_id = ?1",
            params![run_id, skipped_result(reason, now).to_string(), now],
        )
        .map_err(|e| err(format!("Failed to skip automation run. {e}")))?;
        crate::automation::publish_run_upserted_for_id(conn, run_id);
    }
    Ok(())
}

fn complete_deferred_one_shot(
    conn: &rusqlite::Connection,
    definition: &AutomationDefinitionData,
    now: &str,
) -> Result<(), WsErr> {
    let schedule_type = definition
        .schedule
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("");
    if schedule_type != "once" {
        return Ok(());
    }
    let changed = conn
        .execute(
            "UPDATE automation_definitions \
             SET enabled = 0, next_run_at = NULL, disabled_reason = 'schedule', \
                 disabled_at = ?2, updated_at = ?2 \
             WHERE automation_id = ?1",
            params![definition.id, now],
        )
        .map_err(|e| err(format!("Failed to complete deferred one-shot automation. {e}")))?;
    if changed > 0 {
        crate::automation::publish_definition_upserted_for_id(conn, &definition.id);
    }
    Ok(())
}

fn reserve_deferred_run(
    conn: &rusqlite::Connection,
    run_id: &str,
    thread_id: &str,
    now: &str,
) -> Result<bool, WsErr> {
    let changed = conn
        .execute(
            "UPDATE automation_runs \
             SET thread_id = ?2, deferred_until = NULL, updated_at = ?3 \
             WHERE run_id = ?1 \
               AND status = 'pending' \
               AND deferred_until IS NOT NULL \
               AND EXISTS ( \
                 SELECT 1 FROM automation_definitions definitions \
                 WHERE definitions.automation_id = automation_runs.automation_id \
                   AND definitions.enabled = 1 \
                   AND definitions.archived_at IS NULL \
               ) \
               AND NOT EXISTS ( \
                 SELECT 1 FROM automation_runs active_runs \
                 WHERE active_runs.thread_id = ?2 \
                   AND active_runs.run_id <> ?1 \
                   AND active_runs.status IN ('pending', 'claimed', 'running', 'waiting-for-approval') \
               )",
            params![run_id, thread_id, now],
        )
        .map_err(|e| err(format!("Failed to reserve deferred automation run. {e}")))?;
    Ok(changed == 1)
}

struct PendingDispatch {
    run_id: String,
    automation: AutomationDefinitionData,
    scheduled_for: String,
}

fn pending_dispatch(
    run_id: &str,
    definition: AutomationDefinitionData,
    scheduled_for: String,
) -> PendingDispatch {
    PendingDispatch {
        run_id: run_id.to_string(),
        automation: definition,
        scheduled_for,
    }
}

/// Upstream `retryDeferredRun` up to the dispatch step. Returns a pending
/// dispatch only when the run is eligible to start now.
fn prepare_deferred_retry(
    conn: &rusqlite::Connection,
    run_id: &str,
    now: &str,
) -> Result<Option<PendingDispatch>, WsErr> {
    let settings = crate::server_settings::current();
    prepare_deferred_retry_with_settings(conn, run_id, now, &settings)
}

fn prepare_deferred_retry_with_settings(
    conn: &rusqlite::Connection,
    run_id: &str,
    now: &str,
    settings: &Value,
) -> Result<Option<PendingDispatch>, WsErr> {
    let Some((automation_id, scheduled_for, stored_thread_id)) = load_deferred_run(conn, run_id)?
    else {
        return Ok(None);
    };
    let Some(definition) = load_automation_any(conn, &automation_id) else {
        return Ok(None);
    };
    if definition.archived_at.is_some() || !definition.enabled {
        return Ok(None);
    }
    if provider_disabled_reason_with_settings(&definition, settings).is_some() {
        set_run_deferred(conn, run_id, &retry_after_now(now), now)?;
        return Ok(None);
    }
    if !automation_continues_thread(&definition.mode) {
        let planned_thread_id = stored_thread_id.unwrap_or_else(|| format!("{run_id}-thread"));
        if !reserve_deferred_run(conn, run_id, &planned_thread_id, now)? {
            return Ok(None);
        }
        complete_deferred_one_shot(conn, &definition, now)?;
        return Ok(Some(pending_dispatch(run_id, definition, scheduled_for)));
    }
    let (expired, deferred_until) = heartbeat_defer_state(&scheduled_for, now);
    let continuation = continuation_thread_id(&definition);
    let (active_runs, pending_completion_evaluations) = match &continuation {
        Some(thread_id) => heartbeat_thread_run_state(conn, thread_id)?,
        None => (0, 0),
    };
    let eligibility_reason = if active_runs > 0 {
        Some("Target thread has an active automation run.".to_string())
    } else if pending_completion_evaluations > 0 {
        Some("Target thread has a pending automation stop evaluation.".to_string())
    } else {
        continuation_eligibility(conn, &definition, now)?
    };
    if let Some(reason) = eligibility_reason {
        if expired {
            mark_run_skipped(conn, run_id, &reason, now)?;
            complete_deferred_one_shot(conn, &definition, now)?;
        } else {
            set_run_deferred(conn, run_id, &deferred_until, now)?;
        }
        return Ok(None);
    }
    let Some(thread_id) = continuation else {
        mark_run_skipped(
            conn,
            run_id,
            "Heartbeat target thread was not found.",
            now,
        )?;
        complete_deferred_one_shot(conn, &definition, now)?;
        return Ok(None);
    };
    if !reserve_deferred_run(conn, run_id, &thread_id, now)? {
        set_run_deferred(conn, run_id, &deferred_until, now)?;
        return Ok(None);
    }
    complete_deferred_one_shot(conn, &definition, now)?;
    Ok(Some(pending_dispatch(run_id, definition, scheduled_for)))
}

/// Upstream `listDueDeferredRuns`: due deferred rows ordered by retry time,
/// creation time, and id, bounded by the shared pass limit.
fn list_due_deferred_runs(
    conn: &rusqlite::Connection,
    now: &str,
    limit: usize,
) -> Result<Vec<String>, WsErr> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut stmt = conn
        .prepare(
            "SELECT runs.run_id FROM automation_runs runs \
             INNER JOIN automation_definitions definitions \
               ON definitions.automation_id = runs.automation_id \
             WHERE runs.status = 'pending' \
               AND runs.deferred_until IS NOT NULL \
               AND runs.deferred_until <= ?1 \
               AND definitions.enabled = 1 \
               AND definitions.archived_at IS NULL \
             ORDER BY runs.deferred_until ASC, runs.created_at ASC, runs.run_id ASC \
             LIMIT ?2",
        )
        .map_err(|e| err(format!("automation deferred scan: {e}")))?;
    let rows = stmt
        .query_map(params![now, limit as i64], |row| row.get::<_, String>(0))
        .map_err(|e| err(format!("automation deferred scan: {e}")))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| err(format!("automation deferred scan: {e}")))?);
    }
    Ok(out)
}

/// Upstream `listDueDefinitions`: enabled, non-archived, non-pending-proposal
/// definitions due at `now`, excluding heartbeats with a pending deferred run,
/// ordered by next run time then id and bounded by the remaining pass limit.
fn list_due_definitions(
    conn: &rusqlite::Connection,
    now: &str,
    limit: usize,
) -> Result<Vec<DueAutomation>, WsErr> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {DEF_LOAD_COLS} FROM automation_definitions \
             WHERE enabled = 1 AND archived_at IS NULL \
               AND proposal_state IS NOT 'pending' \
               AND next_run_at IS NOT NULL AND next_run_at <= ?1 \
               AND NOT ( \
                 mode = 'heartbeat' AND EXISTS ( \
                   SELECT 1 FROM automation_runs deferred_runs \
                   WHERE deferred_runs.automation_id = automation_definitions.automation_id \
                     AND deferred_runs.status = 'pending' \
                     AND deferred_runs.deferred_until IS NOT NULL \
                 ) \
               ) \
             ORDER BY next_run_at ASC, automation_id ASC \
             LIMIT ?2"
        ))
        .map_err(|e| err(format!("automation due scan: {e}")))?;
    let rows = stmt
        .query_map(params![now, limit as i64], definition_from_load_row)
        .map_err(|e| err(format!("automation due scan: {e}")))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| err(format!("automation due scan: {e}")))?);
    }
    Ok(out)
}

/// Upstream `runDueOnce`: acquire/refresh the scheduler lease, process due
/// deferred runs first, then due definitions with the remaining pass budget.
/// Returns `false` when another owner holds an unexpired lease.
fn run_due_once_on<F>(
    conn: &rusqlite::Connection,
    now: &str,
    owner_id: &str,
    pass_limit: usize,
    dispatch: &mut F,
) -> Result<bool, WsErr>
where
    F: FnMut(&PendingDispatch) -> Result<(), WsErr>,
{
    let settings = crate::server_settings::current();
    run_due_once_with_settings(conn, now, owner_id, pass_limit, &settings, dispatch)
}

fn run_due_once_with_settings<F>(
    conn: &rusqlite::Connection,
    now: &str,
    owner_id: &str,
    pass_limit: usize,
    settings: &Value,
    dispatch: &mut F,
) -> Result<bool, WsErr>
where
    F: FnMut(&PendingDispatch) -> Result<(), WsErr>,
{
    if !try_acquire_scheduler_lease(conn, owner_id, now)? {
        return Ok(false);
    }
    let schedule_install_salt = crate::automation::get_or_create_install_salt(conn, now)?;
    let deferred_runs = list_due_deferred_runs(conn, now, pass_limit)?;
    let mut dispatched_deferred = 0usize;
    for run_id in deferred_runs {
        match prepare_deferred_retry_with_settings(conn, &run_id, now, settings) {
            Ok(Some(job)) => {
                dispatched_deferred += 1;
                if let Err(e) = dispatch(&job) {
                    eprintln!(
                        "automation deferred run failed for {}: {}",
                        job.run_id, e.0
                    );
                }
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("automation deferred run failed for {}: {}", run_id, e.0);
            }
        }
    }
    let remaining = pass_limit.saturating_sub(dispatched_deferred);
    if remaining == 0 {
        return Ok(true);
    }
    let definitions = list_due_definitions(conn, now, remaining)?;
    for automation in definitions {
        if let Some(max_iterations) = automation.max_iterations
            && automation.iteration_count >= max_iterations
        {
            match conn.execute(
                "UPDATE automation_definitions \
                 SET enabled = 0, next_run_at = NULL, disabled_reason = 'max-iterations', \
                     disabled_at = ?2, updated_at = ?2 \
                 WHERE automation_id = ?1 AND enabled = 1 AND archived_at IS NULL",
                params![automation.id, now],
            ) {
                Ok(changed) => {
                    if changed > 0 {
                        crate::automation::publish_definition_upserted_for_id(
                            conn,
                            &automation.id,
                        );
                    }
                }
                Err(e) => eprintln!(
                    "automation occurrence failed for {}: {e}",
                    automation.id
                ),
            }
            continue;
        }
        match fire_occurrence_on(
            conn,
            &automation,
            now,
            settings,
            &schedule_install_salt,
        ) {
            Ok(Some(job)) => {
                if let Err(e) = dispatch(&job) {
                    eprintln!(
                        "automation scheduled run failed for {}: {}",
                        automation.id, e.0
                    );
                }
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!(
                    "automation scheduled run failed for {}: {}",
                    automation.id, e.0
                );
            }
        }
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn claim_scheduled_run_on(
    conn: &rusqlite::Connection,
    automation: &DueAutomation,
    scheduled_for: &str,
    now: &str,
    next_run_at: Option<&str>,
    consume_iteration: bool,
    thread_id_override: Option<Option<&str>>,
    deferred_until: Option<&str>,
) -> Result<Option<String>, WsErr> {
    let run_id = uuid_v4();
    let continuation = continuation_thread_id(automation);
    let thread_id: Option<String> = match thread_id_override {
        Some(override_value) => override_value.map(str::to_string),
        None => match &continuation {
            None => Some(format!("{run_id}-thread")),
            Some(thread_id) => {
                if deferred_until.is_some() {
                    None
                } else {
                    Some(thread_id.clone())
                }
            }
        },
    };
    let thread_create_command_id = if continuation.is_none() {
        Some(format!("{run_id}-thread-create"))
    } else {
        None
    };
    let permission_snapshot = make_permission_snapshot(automation, now).to_string();
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| err(format!("automation tx: {e}")))?;
    let inserted = tx
        .execute(
            "INSERT OR IGNORE INTO automation_runs
             (run_id, automation_id, project_id, thread_id, turn_id, trigger_type, status,
              scheduled_for, deferred_until, claimed_by, claimed_at, lease_expires_at,
              started_at, finished_at, thread_create_command_id, turn_start_command_id,
              message_id, error, result_json, permission_snapshot_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, NULL, 'scheduled', 'pending', ?5, ?6, NULL, NULL, NULL,
                     NULL, NULL, ?7, ?8, ?9, NULL, NULL, ?10, ?11, ?11)",
            params![
                run_id,
                automation.id,
                automation.project_id,
                thread_id,
                scheduled_for,
                deferred_until,
                thread_create_command_id,
                format!("{run_id}-turn-start"),
                format!("{run_id}-message"),
                permission_snapshot,
                now,
            ],
        )
        .map_err(|e| err(format!("automation run insert: {e}")))?;
    let inserted = inserted > 0;
    let consume = if inserted && consume_iteration { 1 } else { 0 };
    let updated = tx
        .execute(
            "UPDATE automation_definitions \
             SET iteration_count = iteration_count + ?4, updated_at = ?2 \
             WHERE automation_id = ?1 \
               AND archived_at IS NULL \
               AND enabled = 1 \
               AND updated_at = ?3 \
               AND (max_iterations IS NULL OR iteration_count < max_iterations)",
            params![automation.id, now, automation.updated_at, consume],
        )
        .map_err(|e| err(format!("automation claim: {e}")))?;
    if updated != 1 {
        tx.rollback().ok();
        return Ok(None);
    }
    tx.execute(
        "UPDATE automation_definitions SET next_run_at = ?2, updated_at = ?3 WHERE automation_id = ?1",
        params![automation.id, next_run_at, now],
    )
    .map_err(|e| err(format!("automation schedule advance: {e}")))?;
    tx.commit()
        .map_err(|e| err(format!("automation tx commit: {e}")))?;
    if inserted {
        crate::automation::publish_run_upserted_for_id(conn, &run_id);
    }
    crate::automation::publish_definition_upserted_for_id(conn, &automation.id);
    Ok(inserted.then_some(run_id))
}

fn is_before_iso(value: &str, comparison: &str) -> bool {
    match (parse_iso_ms_opt(value), parse_iso_ms_opt(comparison)) {
        (Some(value_ms), Some(comparison_ms)) => value_ms < comparison_ms,
        _ => false,
    }
}

struct ScheduledOccurrence {
    scheduled_for: String,
    next_run_at: Option<String>,
    skip: bool,
}

/// Upstream `scheduledOccurrenceForDefinition`: apply the misfire policy to
/// the planned occurrence and advance the schedule from the chosen slot.
fn scheduled_occurrence_for_definition(
    automation: &DueAutomation,
    now: &str,
    jitter_context: Option<(&str, &str)>,
) -> ScheduledOccurrence {
    let planned_scheduled_for = automation
        .next_run_at
        .clone()
        .unwrap_or_else(|| now.to_string());
    let missed = is_before_iso(&planned_scheduled_for, now);
    let scheduled_for = if missed && automation.misfire_policy == "run-latest" {
        now.to_string()
    } else {
        planned_scheduled_for
    };
    let next_run_at = crate::automation_schedule::compute_next_run_at_after(
        &automation.schedule,
        &scheduled_for,
        now,
        jitter_context,
    )
    .ok()
    .flatten();
    let skip = missed && automation.misfire_policy == "skip";
    ScheduledOccurrence {
        scheduled_for,
        next_run_at,
        skip,
    }
}

/// Upstream `runDueDefinition`'s skip branch: durably record the missed
/// occurrence as a skipped run without consuming an iteration, then advance
/// (or complete a one-shot) in the same transaction.
fn record_skipped_occurrence_on(
    conn: &rusqlite::Connection,
    automation: &DueAutomation,
    scheduled_for: &str,
    next_run_at: Option<&str>,
    now: &str,
) -> Result<(), WsErr> {
    const SKIP_REASON: &str = "Scheduled occurrence was missed.";
    let run_id = uuid_v4();
    let continuation = continuation_thread_id(automation);
    let thread_create_command_id = if continuation.is_none() {
        Some(format!("{run_id}-thread-create"))
    } else {
        None
    };
    let permission_snapshot = make_permission_snapshot(automation, now).to_string();
    let result_json = skipped_result(SKIP_REASON, now).to_string();
    let schedule_type = automation
        .schedule
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| err(format!("automation tx: {e}")))?;
    let inserted = tx
        .execute(
            "INSERT OR IGNORE INTO automation_runs
             (run_id, automation_id, project_id, thread_id, turn_id, trigger_type, status,
              scheduled_for, deferred_until, claimed_by, claimed_at, lease_expires_at,
              started_at, finished_at, thread_create_command_id, turn_start_command_id,
              message_id, error, result_json, permission_snapshot_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, NULL, NULL, 'scheduled', 'skipped', ?4, NULL, NULL, NULL, NULL,
                     NULL, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)",
            params![
            run_id,
            automation.id,
            automation.project_id,
            scheduled_for,
            now,
            thread_create_command_id,
            format!("{run_id}-turn-start"),
            format!("{run_id}-message"),
            SKIP_REASON,
            result_json,
            permission_snapshot,
            now,
        ],
    )
    .map_err(|e| err(format!("automation run insert: {e}")))?;
    let changed = if schedule_type == "once" && next_run_at.is_none() {
        tx.execute(
            "UPDATE automation_definitions
             SET enabled = 0, next_run_at = NULL, disabled_reason = 'schedule',
                 disabled_at = ?2, updated_at = ?2
             WHERE automation_id = ?1
               AND archived_at IS NULL
               AND enabled = 1
               AND updated_at = ?3",
            params![automation.id, now, automation.updated_at],
        )
        .map_err(|e| err(format!("automation schedule advance: {e}")))?
    } else {
        tx.execute(
            "UPDATE automation_definitions
             SET next_run_at = ?2, updated_at = ?3
             WHERE automation_id = ?1
               AND archived_at IS NULL
               AND enabled = 1
               AND updated_at = ?4",
            params![automation.id, next_run_at, now, automation.updated_at],
        )
        .map_err(|e| err(format!("automation schedule advance: {e}")))?
    };
    if changed != 1 {
        tx.rollback().ok();
        return Ok(());
    }
    tx.commit()
        .map_err(|e| err(format!("automation tx commit: {e}")))?;
    if inserted > 0 {
        crate::automation::publish_run_upserted_for_id(conn, &run_id);
    }
    if changed == 1 {
        crate::automation::publish_definition_upserted_for_id(conn, &automation.id);
    }
    Ok(())
}

fn fire_occurrence_on(
    conn: &rusqlite::Connection,
    automation: &DueAutomation,
    now: &str,
    settings: &Value,
    schedule_install_salt: &str,
) -> Result<Option<PendingDispatch>, WsErr> {
    if automation.proposal_state.as_deref() == Some("pending") {
        return Ok(None);
    }
    let occurrence = scheduled_occurrence_for_definition(
        automation,
        now,
        Some((schedule_install_salt, &automation.id)),
    );
    let scheduled_for = occurrence.scheduled_for;
    let next = occurrence.next_run_at;
    let schedule_type = automation
        .schedule
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("");
    if occurrence.skip {
        record_skipped_occurrence_on(conn, automation, &scheduled_for, next.as_deref(), now)?;
        return Ok(None);
    }
    if let Some(disabled_reason) = provider_disabled_reason_with_settings(automation, settings) {
        if schedule_type == "once" {
            let deferred_until = retry_after_now(now);
            claim_scheduled_run_on(
                conn,
                automation,
                &scheduled_for,
                now,
                next.as_deref(),
                true,
                None,
                Some(&deferred_until),
            )?;
            return Ok(None);
        }
        let claimed = claim_scheduled_run_on(
            conn,
            automation,
            &scheduled_for,
            now,
            next.as_deref(),
            false,
            Some(None),
            None,
        )?;
        if let Some(run_id) = claimed {
            mark_run_skipped(conn, &run_id, &disabled_reason, now)?;
        }
        return Ok(None);
    }
    if automation_requires_target_thread(&automation.mode)
        && continuation_thread_id(automation).is_none()
    {
        return Err(err(
            "Heartbeat automation has no target thread to continue.",
        ));
    }

    let run_id = uuid_v4();
    let continuation = continuation_thread_id(automation);
    let (eligibility_reason, expired) = if let Some(thread_id) = &continuation {
        let (active_runs, pending_completion_evaluations) =
            heartbeat_thread_run_state(conn, thread_id)?;
        let reason = if active_runs > 0 {
            Some("Target thread has an active automation run.".to_string())
        } else if pending_completion_evaluations > 0 {
            Some("Target thread has a pending automation stop evaluation.".to_string())
        } else {
            continuation_eligibility(conn, automation, now)?
        };
        let expired = reason
            .as_ref()
            .is_some_and(|_| heartbeat_defer_state(&scheduled_for, now).0);
        (reason, expired)
    } else {
        (None, false)
    };
    let deferred_until = if eligibility_reason.is_some() && !expired {
        Some(heartbeat_defer_state(&scheduled_for, now).1)
    } else {
        None
    };
    let skipped_reason = if expired {
        eligibility_reason.clone()
    } else {
        None
    };
    let thread_id: Option<String> = if eligibility_reason.is_some() {
        None
    } else {
        Some(
            continuation
                .clone()
                .unwrap_or_else(|| format!("{run_id}-thread")),
        )
    };
    let thread_create_command_id = if eligibility_reason.is_some() || continuation.is_some() {
        None
    } else {
        Some(format!("{run_id}-thread-create"))
    };
    let permission_snapshot = make_permission_snapshot(automation, now).to_string();
    let status = if skipped_reason.is_some() {
        "skipped"
    } else {
        "pending"
    };
    let finished_at = skipped_reason.as_ref().map(|_| now.to_string());
    let skipped_result_json = skipped_reason
        .as_ref()
        .map(|reason| skipped_result(reason, now).to_string());
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| err(format!("automation tx: {e}")))?;
    // `scheduled` is the contract trigger value and the partial unique index
    // target, so INSERT OR IGNORE dedupes a replayed occurrence.
    let inserted = tx
        .execute(
            "INSERT OR IGNORE INTO automation_runs
             (run_id, automation_id, project_id, thread_id, turn_id, trigger_type, status,
              scheduled_for, deferred_until, claimed_by, claimed_at, lease_expires_at,
              started_at, finished_at, thread_create_command_id, turn_start_command_id,
              message_id, error, result_json, permission_snapshot_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, NULL, 'scheduled', ?5, ?6, ?7, NULL, NULL, NULL,
                     NULL, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15)",
            params![
                run_id,
                automation.id,
                automation.project_id,
                thread_id,
                status,
                scheduled_for,
                deferred_until,
                finished_at,
                thread_create_command_id,
                format!("{run_id}-turn-start"),
                format!("{run_id}-message"),
                skipped_reason,
                skipped_result_json,
                permission_snapshot,
                now,
            ],
        )
        .map_err(|e| err(format!("automation run insert: {e}")))?;
    let inserted = inserted > 0;
    // Upstream `createRunAndIncrementDefinition` still applies the schedule
    // advance and runnability check when the occurrence row already existed
    // (e.g. a crash left a durable run before the schedule moved), counting no
    // extra iteration and never re-dispatching.
    let consume_iteration = if inserted { 1 } else { 0 };
    let updated = tx
        .execute(
            "UPDATE automation_definitions \
             SET iteration_count = iteration_count + ?4, updated_at = ?2 \
             WHERE automation_id = ?1 \
               AND archived_at IS NULL \
               AND enabled = 1 \
               AND updated_at = ?3 \
               AND (max_iterations IS NULL OR iteration_count < max_iterations)",
            params![automation.id, now, automation.updated_at, consume_iteration],
        )
        .map_err(|e| err(format!("automation claim: {e}")))?;
    if updated != 1 {
        tx.rollback().ok();
        return Ok(None);
    }
    let complete_deferred_one_shot =
        inserted && schedule_type == "once" && skipped_reason.is_some();
    let disable_once =
        eligibility_reason.is_none() && schedule_type == "once" && next.is_none();
    if complete_deferred_one_shot || disable_once {
        tx.execute(
            "UPDATE automation_definitions \
             SET enabled = 0, next_run_at = NULL, disabled_reason = 'schedule', \
                 disabled_at = ?2, updated_at = ?2 \
             WHERE automation_id = ?1",
            params![automation.id, now],
        )
        .map_err(|e| err(format!("automation schedule advance: {e}")))?;
    } else {
        tx.execute(
            "UPDATE automation_definitions SET next_run_at = ?2, updated_at = ?3 WHERE automation_id = ?1",
            params![automation.id, next, now],
        )
        .map_err(|e| err(format!("automation schedule advance: {e}")))?;
    }
    tx.commit()
        .map_err(|e| err(format!("automation tx commit: {e}")))?;
    if inserted {
        crate::automation::publish_run_upserted_for_id(conn, &run_id);
    }
    crate::automation::publish_definition_upserted_for_id(conn, &automation.id);

    // Dispatch outside the transaction: thread/turn creation is engine work.
    if inserted && eligibility_reason.is_none() {
        Ok(Some(pending_dispatch(
            &run_id,
            automation.clone(),
            scheduled_for,
        )))
    } else {
        Ok(None)
    }
}

fn result_summary(value: Option<&str>, fallback: Option<&str>) -> Option<String> {
    let candidate = value.or(fallback).unwrap_or("");
    let trimmed = candidate.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.chars().take(2_000).collect())
    }
}

fn dispatch_failed_result(summary: &str) -> Value {
    let summary_value = result_summary(Some(summary), Some("Automation run needs attention."));
    json!({
        "outcome": "needs-attention",
        "summary": summary_value.map(Value::String).unwrap_or(Value::Null),
        "severity": "error",
        "unread": true,
        "archivedAt": null,
    })
}

fn summary_with_notice(base_summary: &str, notice: &str) -> Option<String> {
    let normalized = base_summary.trim();
    if normalized.is_empty() {
        return result_summary(Some(notice), None);
    }
    let notice_chars = notice.chars().count();
    let available = 2_000usize.saturating_sub(notice_chars + 2);
    let truncated: String = normalized.chars().take(available).collect();
    result_summary(
        Some(&format!("{}\n\n{}", truncated.trim_end(), notice)),
        None,
    )
}

/// Upstream `markRunStarted`: claim the run durably before any thread/turn
/// side effects and re-check that it is still dispatching.
fn mark_run_started(
    conn: &rusqlite::Connection,
    run_id: &str,
    thread_id: &str,
    message_id: &str,
    thread_create_command_id: Option<&str>,
    turn_start_command_id: &str,
    now: &str,
) -> Result<(), WsErr> {
    conn.execute(
        "UPDATE automation_runs \
         SET status = 'running', \
             thread_id = ?2, \
             message_id = ?3, \
             thread_create_command_id = ?4, \
             turn_start_command_id = ?5, \
             deferred_until = NULL, \
             started_at = ?6, \
             updated_at = ?6 \
         WHERE run_id = ?1 \
           AND status IN ('pending', 'claimed', 'waiting-for-approval')",
        params![
            run_id,
            thread_id,
            message_id,
            thread_create_command_id,
            turn_start_command_id,
            now
        ],
    )
    .map_err(|e| err(format!("Failed to update automation run. {e}")))?;
    let status: Option<String> = conn
        .query_row(
            "SELECT status FROM automation_runs WHERE run_id = ?1",
            params![run_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| err(format!("Failed to load automation run. {e}")))?;
    if status.is_none() {
        return Err(err("Automation run no longer exists."));
    }
    crate::automation::publish_run_upserted_for_id(conn, run_id);
    match status.as_deref() {
        Some("running") => Ok(()),
        Some(_) => Err(err("Automation run was cancelled before dispatch started.")),
        None => Err(err("Automation run no longer exists.")),
    }
}

fn require_run_still_dispatching(
    conn: &rusqlite::Connection,
    run_id: &str,
    detail: &str,
) -> Result<(), WsErr> {
    let status: Option<String> = conn
        .query_row(
            "SELECT status FROM automation_runs WHERE run_id = ?1",
            params![run_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| err(format!("Failed to load automation run. {e}")))?;
    match status.as_deref() {
        Some("running") => Ok(()),
        Some(_) => {
            crate::automation::publish_run_upserted_for_id(conn, run_id);
            Err(err(detail))
        }
        None => Err(err("Automation run no longer exists.")),
    }
}

/// Upstream `markRunFailed` plus failure accounting: terminalize the run
/// atomically, increment consecutive failures, auto-disable at the configured
/// threshold, otherwise stop at max iterations, and record the failed result.
fn mark_run_dispatch_failed(
    conn: &rusqlite::Connection,
    run_id: &str,
    error: &str,
    now: &str,
) -> Result<(), WsErr> {
    let summary: String = error.trim().chars().take(4_000).collect();
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| err(format!("Failed to update automation run. {e}")))?;
    let changed = tx
        .execute(
            "UPDATE automation_runs \
             SET status = 'failed', \
                 error = ?2, \
                 finished_at = ?3, \
                 updated_at = ?3, \
                 deferred_until = NULL, \
                 lease_expires_at = NULL, \
                 claimed_by = NULL \
             WHERE run_id = ?1 \
               AND status NOT IN ('succeeded', 'failed', 'cancelled', 'interrupted', 'skipped')",
            params![run_id, summary, now],
        )
        .map_err(|e| err(format!("Failed to update automation run. {e}")))?;
    if changed == 0 {
        tx.rollback().ok();
        // Upstream markRunFailed still returns the current row without a
        // transition; the dispatch catch publishes it before re-raising.
        crate::automation::publish_run_upserted_for_id(conn, run_id);
        return Ok(());
    }
    let automation_id: Option<String> = tx
        .query_row(
            "SELECT automation_id FROM automation_runs WHERE run_id = ?1",
            params![run_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| err(format!("Failed to update automation run. {e}")))?;
    let mut accounting: Option<(i64, bool)> = None;
    if let Some(automation_id) = automation_id.as_deref() {
        let failure_condition = "stop_after_consecutive_failures IS NOT NULL \
                                 AND COALESCE(consecutive_failure_count, 0) + 1 >= stop_after_consecutive_failures";
        accounting = tx
            .query_row(
                &format!(
                    "UPDATE automation_definitions \
                     SET consecutive_failure_count = COALESCE(consecutive_failure_count, 0) + 1, \
                         enabled = CASE WHEN {failure_condition} THEN 0 ELSE enabled END, \
                         next_run_at = CASE WHEN {failure_condition} THEN NULL ELSE next_run_at END, \
                         disabled_reason = CASE WHEN {failure_condition} THEN 'failures' ELSE disabled_reason END, \
                         disabled_at = CASE WHEN {failure_condition} THEN ?2 ELSE disabled_at END, \
                         updated_at = ?2 \
                     WHERE automation_id = ?1 AND enabled = 1 AND archived_at IS NULL \
                     RETURNING COALESCE(consecutive_failure_count, 0), \
                               CASE WHEN enabled = 0 THEN 1 ELSE 0 END"
                ),
                params![automation_id, now],
                |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0)),
            )
            .optional()
            .map_err(|e| err(format!("Failed to update automation failure accounting. {e}")))?;
    }
    tx.commit()
        .map_err(|e| err(format!("Failed to update automation run. {e}")))?;

    let failed_result = dispatch_failed_result(&summary);
    conn.execute(
        "UPDATE automation_runs SET result_json = ?2, updated_at = ?3 WHERE run_id = ?1",
        params![run_id, failed_result.to_string(), now],
    )
    .map_err(|e| err(format!("Failed to update automation run result. {e}")))?;
    // Upstream publishRunResult updates the result before publishing the
    // failed run, so subscribers never observe a failed row without a result.
    crate::automation::publish_run_upserted_for_id(conn, run_id);

    if let Some((consecutive_failure_count, auto_disabled)) = accounting {
        if auto_disabled {
            if let Some(automation_id) = automation_id.as_deref() {
                crate::automation::publish_definition_upserted_for_id(conn, automation_id);
            }
            let notice = format!(
                "Automation was stopped after {consecutive_failure_count} consecutive failed runs."
            );
            let existing_raw: Option<String> = conn
                .query_row(
                    "SELECT result_json FROM automation_runs WHERE run_id = ?1",
                    params![run_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| err(format!("Failed to update automation run result. {e}")))?;
            let existing = existing_raw
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .and_then(|value| value.as_object().cloned());
            let mut result = existing
                .clone()
                .unwrap_or_else(|| failed_result.as_object().cloned().unwrap_or_default());
            let base_summary = result
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            result.insert(
                "summary".into(),
                summary_with_notice(&base_summary, &notice)
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            );
            if let Some(existing) = existing {
                if let Some(unread) = existing.get("unread") {
                    result.insert("unread".into(), unread.clone());
                }
                if let Some(archived_at) = existing.get("archivedAt") {
                    result.insert("archivedAt".into(), archived_at.clone());
                }
            }
            conn.execute(
                "UPDATE automation_runs SET result_json = ?2, updated_at = ?3 WHERE run_id = ?1",
                params![run_id, Value::Object(result).to_string(), now],
            )
            .map_err(|e| err(format!("Failed to update automation run result. {e}")))?;
            crate::automation::publish_run_upserted_for_id(conn, run_id);
        } else if let Some(automation_id) = automation_id.as_deref() {
            let definition: Option<(i64, Option<String>, Option<i64>, i64)> = conn
                .query_row(
                    "SELECT enabled, archived_at, max_iterations, COALESCE(iteration_count, 0) \
                     FROM automation_definitions WHERE automation_id = ?1",
                    params![automation_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()
                .map_err(|e| err(format!("Failed to update automation failure accounting. {e}")))?;
            if let Some((enabled, archived_at, max_iterations, iterations)) = definition
                && enabled != 0
                && archived_at.is_none()
                && max_iterations.is_some_and(|max| iterations >= max)
            {
                let changed = conn
                    .execute(
                        "UPDATE automation_definitions \
                         SET enabled = 0, next_run_at = NULL, disabled_reason = 'max-iterations', \
                             disabled_at = ?2, updated_at = ?2 \
                         WHERE automation_id = ?1",
                        params![automation_id, now],
                    )
                    .map_err(|e| {
                        err(format!("Failed to update automation failure accounting. {e}"))
                    })?;
                if changed > 0 {
                    crate::automation::publish_definition_upserted_for_id(conn, automation_id);
                }
            }
        }
    }
    Ok(())
}

/// Upstream `attachDefinitionThread`: a dedicated automation attaches its
/// created thread as continuation target once, and the change is published.
fn attach_dedicated_thread_on(
    conn: &rusqlite::Connection,
    automation_id: &str,
    thread_id: &str,
    now: &str,
) -> Result<bool, WsErr> {
    let changed = conn
        .execute(
            "UPDATE automation_definitions SET target_thread_id = ?2, updated_at = ?3 \
             WHERE automation_id = ?1 AND target_thread_id IS NULL",
            params![automation_id, thread_id, now],
        )
        .map_err(|e| err(format!("Failed to attach the automation thread. {e}")))?;
    if changed > 0 {
        crate::automation::publish_definition_upserted_for_id(conn, automation_id);
    }
    Ok(changed > 0)
}

#[derive(Clone, Debug, PartialEq)]
struct ThreadEnvironment {
    env_mode: String,
    branch: Option<String>,
    worktree_path: Option<String>,
    associated_worktree_path: Option<String>,
    associated_worktree_branch: Option<String>,
    associated_worktree_ref: Option<String>,
}

impl ThreadEnvironment {
    fn local() -> Self {
        Self {
            env_mode: "local".to_string(),
            branch: None,
            worktree_path: None,
            associated_worktree_path: None,
            associated_worktree_branch: None,
            associated_worktree_ref: None,
        }
    }
}

#[derive(Clone, Debug)]
struct DispatchProject {
    workspace_root: String,
    scripts: Value,
}

#[derive(Clone, Debug, PartialEq)]
struct GitStatusDetails {
    is_repo: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct DetachedWorktree {
    path: String,
    ref_name: String,
    branch: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct CreateWorktreeRequest {
    cwd: String,
    ref_name: String,
    copy_changes_from: String,
    new_branch: String,
}

#[derive(Clone, Debug, PartialEq)]
struct RemoveWorktreeRequest {
    cwd: String,
    path: String,
    force: bool,
    reclaim_temporary_branch: bool,
}

trait DispatchRuntime {
    fn dispatch_command(&mut self, command: &Value) -> Result<(), WsErr>;
    fn git_status_details(&mut self, cwd: &str) -> Result<GitStatusDetails, WsErr>;
    fn create_detached_worktree(
        &mut self,
        request: &CreateWorktreeRequest,
    ) -> Result<DetachedWorktree, WsErr>;
    fn remove_worktree(&mut self, request: &RemoveWorktreeRequest) -> Result<(), WsErr>;
    fn run_worktree_setup_script(
        &mut self,
        command: &str,
        worktree_path: &str,
    ) -> Result<(), WsErr>;
}

struct ProductionDispatchRuntime;

impl DispatchRuntime for ProductionDispatchRuntime {
    fn dispatch_command(&mut self, command: &Value) -> Result<(), WsErr> {
        crate::orchestration_engine::handle("orchestration.dispatchCommand", command).map(|_| ())
    }

    fn git_status_details(&mut self, cwd: &str) -> Result<GitStatusDetails, WsErr> {
        Ok(GitStatusDetails {
            is_repo: git_is_inside_work_tree(cwd)?,
        })
    }

    fn create_detached_worktree(
        &mut self,
        request: &CreateWorktreeRequest,
    ) -> Result<DetachedWorktree, WsErr> {
        let value = crate::git_domain::handle(
            "git.createDetachedWorktree",
            &json!({
                "cwd": request.cwd,
                "ref": request.ref_name,
                "path": Value::Null,
                "copyChangesFrom": request.copy_changes_from,
                "newBranch": request.new_branch,
            }),
        )?
        .unwrap_or(Value::Null);
        let worktree = value.get("worktree").cloned().unwrap_or(Value::Null);
        let path = worktree
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(str::to_string)
            .ok_or_else(|| err("Failed to create automation worktree."))?;
        let ref_name = worktree
            .get("ref")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|reference| !reference.is_empty())
            .map(str::to_string)
            .ok_or_else(|| err("Failed to create automation worktree."))?;
        let branch = worktree
            .get("branch")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|branch| !branch.is_empty())
            .map(str::to_string);
        Ok(DetachedWorktree {
            path,
            ref_name,
            branch,
        })
    }

    fn remove_worktree(&mut self, request: &RemoveWorktreeRequest) -> Result<(), WsErr> {
        crate::git_domain::handle(
            "git.removeWorktree",
            &json!({
                "cwd": request.cwd,
                "path": request.path,
                "force": request.force,
                "reclaimTemporaryBranch": request.reclaim_temporary_branch,
            }),
        )
        .map(|_| ())
    }

    fn run_worktree_setup_script(
        &mut self,
        command: &str,
        worktree_path: &str,
    ) -> Result<(), WsErr> {
        run_worktree_setup_command(command, worktree_path)
    }
}

fn git_is_inside_work_tree(cwd: &str) -> Result<bool, WsErr> {
    if !std::path::Path::new(cwd).is_dir() {
        return Ok(false);
    }
    let args = ["rev-parse", "--is-inside-work-tree"];
    let output = crate::git_pr::git_timed_output(
        "GitCore.statusDetails.isInsideWorkTree",
        cwd,
        &args,
        Duration::from_secs(5),
    )?;
    if output.code == 0 {
        return Ok(output.stdout.trim() == "true");
    }
    if output.code == 128 && output.stderr.to_lowercase().contains("not a git repository") {
        return Ok(false);
    }
    let detail = {
        let stderr = output.stderr.trim();
        if stderr.is_empty() {
            format!("git {} failed: code={}", args.join(" "), output.code)
        } else {
            stderr.to_string()
        }
    };
    Err(crate::git_pr::git_command_error(
        "GitCore.statusDetails.isInsideWorkTree",
        cwd,
        &args,
        &detail,
    ))
}

const WORKTREE_SETUP_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const WORKTREE_SETUP_MAX_BUFFER_BYTES: usize = 8 * 1024 * 1024;

fn find_worktree_setup_script(scripts: &Value) -> Option<String> {
    scripts.as_array()?.iter().find_map(|script| {
        if script
            .get("runOnWorktreeCreate")
            .and_then(Value::as_bool)
            == Some(true)
        {
            Some(
                script
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            )
        } else {
            None
        }
    })
}

fn build_temporary_worktree_branch_name() -> String {
    let compact = crate::orchestration_engine::uuid_v4()
        .replace('-', "")
        .to_lowercase();
    format!("synara/{}", compact.chars().take(8).collect::<String>())
}

fn run_worktree_setup_command(command: &str, worktree_path: &str) -> Result<(), WsErr> {
    #[cfg(windows)]
    let (shell, args) = (
        std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".to_string()),
        vec![
            "/d".to_string(),
            "/s".to_string(),
            "/c".to_string(),
            command.to_string(),
        ],
    );
    #[cfg(not(windows))]
    let (shell, args) = (
        std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string()),
        vec!["-lc".to_string(), command.to_string()],
    );
    let mut process = std::process::Command::new(&shell);
    process
        .args(&args)
        .current_dir(worktree_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let label = format!("{shell} {}", args.join(" "));
    let output = crate::process_command::run_command_capture_with_timeout(
        process,
        WORKTREE_SETUP_TIMEOUT,
        None,
        crate::process_command::CliCommandOptions {
            max_buffer_bytes: WORKTREE_SETUP_MAX_BUFFER_BYTES,
            output_mode: crate::process_command::CliOutputMode::Error,
        },
    )
    .map_err(|error| {
        let message = match &error {
            crate::process_command::CliCommandError::Spawn(detail) => {
                format!("Failed to run {label}: {detail}")
            }
            _ => error.message().to_string(),
        };
        err(message)
    })?;
    let with_stderr = |message: String| {
        let stderr = output.stderr.trim();
        if stderr.is_empty() {
            message
        } else {
            format!("{message} {stderr}")
        }
    };
    if output.timed_out {
        return Err(err(with_stderr(format!("{label} timed out."))));
    }
    if output.code != 0 {
        return Err(err(with_stderr(format!(
            "{label} failed (code={}, signal=null).",
            output.code
        ))));
    }
    Ok(())
}

fn load_dispatch_project(
    conn: &rusqlite::Connection,
    project_id: &str,
) -> Result<DispatchProject, WsErr> {
    let row = conn
        .query_row(
            "SELECT workspace_root, scripts_json FROM projection_projects \
             WHERE project_id = ?1 AND deleted_at IS NULL",
            params![project_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()
        .map_err(|_| err("Failed to load project snapshot."))?;
    let Some((workspace_root, scripts_json)) = row else {
        return Err(err("Automation project was not found."));
    };
    let scripts = scripts_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .filter(Value::is_array)
        .unwrap_or_else(|| json!([]));
    Ok(DispatchProject {
        workspace_root,
        scripts,
    })
}

fn require_local_checkout_acknowledgement(
    definition: &AutomationDefinitionData,
) -> Result<(), WsErr> {
    if definition
        .acknowledged_risks
        .iter()
        .any(|risk| risk == "local-checkout")
    {
        Ok(())
    } else {
        Err(err(
            "Automation local checkout fallback requires an explicit acknowledgement.",
        ))
    }
}

fn resolve_thread_environment(
    definition: &AutomationDefinitionData,
    project: &DispatchProject,
    require_before_worktree_create: &mut dyn FnMut() -> Result<(), WsErr>,
    runtime: &mut dyn DispatchRuntime,
) -> Result<ThreadEnvironment, WsErr> {
    if definition.worktree_mode == "local" {
        require_local_checkout_acknowledgement(definition)?;
        return Ok(ThreadEnvironment::local());
    }
    let resolved = (|| -> Result<ThreadEnvironment, WsErr> {
        let status = runtime
            .git_status_details(&project.workspace_root)
            .map_err(|_| err("Failed to inspect project Git status."))?;
        if !status.is_repo {
            if definition.worktree_mode == "worktree" {
                return Err(err(
                    "Automation requires a Git worktree, but the project is not a Git repository.",
                ));
            }
            require_local_checkout_acknowledgement(definition)?;
            return Ok(ThreadEnvironment::local());
        }
        require_before_worktree_create()?;
        let new_branch = build_temporary_worktree_branch_name();
        let created = runtime
            .create_detached_worktree(&CreateWorktreeRequest {
                cwd: project.workspace_root.clone(),
                ref_name: "HEAD".to_string(),
                copy_changes_from: project.workspace_root.clone(),
                new_branch: new_branch.clone(),
            })
            .map_err(|_| err("Failed to create automation worktree."))?;
        let branch = created.branch.clone().or(Some(new_branch));
        Ok(ThreadEnvironment {
            env_mode: "worktree".to_string(),
            branch: branch.clone(),
            worktree_path: Some(created.path.clone()),
            associated_worktree_path: Some(created.path),
            associated_worktree_branch: branch,
            associated_worktree_ref: Some(created.ref_name),
        })
    })();
    match resolved {
        Ok(environment) => Ok(environment),
        Err(error) => {
            if definition.worktree_mode == "auto" {
                require_local_checkout_acknowledgement(definition)?;
                Ok(ThreadEnvironment::local())
            } else {
                Err(error)
            }
        }
    }
}

fn cleanup_unattached_worktree(
    runtime: &mut dyn DispatchRuntime,
    definition: &AutomationDefinitionData,
    run_id: &str,
    project: &DispatchProject,
    environment: &ThreadEnvironment,
    reason: &str,
) {
    if environment.env_mode != "worktree" {
        return;
    }
    let Some(path) = environment
        .associated_worktree_path
        .as_deref()
        .filter(|path| !path.is_empty())
    else {
        return;
    };
    if let Err(error) = runtime.remove_worktree(&RemoveWorktreeRequest {
        cwd: project.workspace_root.clone(),
        path: path.to_string(),
        force: true,
        reclaim_temporary_branch: true,
    }) {
        eprintln!(
            "automation unattached worktree cleanup failed: automationId={} runId={} path={} reason={} error={}",
            definition.id, run_id, path, reason, error.0
        );
    }
}

fn nullable_env_value(value: &Option<String>) -> Value {
    match value {
        Some(value) => json!(value),
        None => Value::Null,
    }
}

fn dispatch_run(
    run_id: &str,
    automation: &DueAutomation,
    scheduled_for: &str,
    now: &str,
) -> Result<(), WsErr> {
    let mut runtime = ProductionDispatchRuntime;
    let mut open_state = || open_state_rw();
    dispatch_run_with(
        &mut open_state,
        &mut runtime,
        run_id,
        automation,
        scheduled_for,
        now,
    )
}

fn dispatch_run_with(
    open_state: &mut dyn FnMut() -> Result<rusqlite::Connection, WsErr>,
    runtime: &mut dyn DispatchRuntime,
    run_id: &str,
    automation: &DueAutomation,
    scheduled_for: &str,
    now: &str,
) -> Result<(), WsErr> {
    match dispatch_run_inner_on(open_state, runtime, run_id, automation, scheduled_for, now) {
        Ok(()) => Ok(()),
        Err(error) => {
            let failed_at = iso_now();
            match open_state() {
                Ok(conn) => {
                    if let Err(mark_error) =
                        mark_run_dispatch_failed(&conn, run_id, &error.0, &failed_at)
                    {
                        eprintln!(
                            "automation dispatch failure could not be recorded for {}: {}",
                            run_id, mark_error.0
                        );
                    }
                }
                Err(_) => {
                    eprintln!(
                        "automation dispatch failure could not be recorded for {}: state db unavailable",
                        run_id
                    );
                }
            }
            Err(error)
        }
    }
}

fn dispatch_run_inner_on(
    open_state: &mut dyn FnMut() -> Result<rusqlite::Connection, WsErr>,
    runtime: &mut dyn DispatchRuntime,
    run_id: &str,
    automation: &DueAutomation,
    scheduled_for: &str,
    now: &str,
) -> Result<(), WsErr> {
    // Dedicated and heartbeat automations continue their target thread;
    // standalone (and the first run of a dedicated one) create a fresh thread.
    let continuation = continuation_thread_id(automation);
    if automation_requires_target_thread(&automation.mode) && continuation.is_none() {
        return Err(err(
            "Heartbeat automation has no target thread to continue.",
        ));
    }
    let owns_thread = automation.mode == "dedicated";
    let thread_id = continuation
        .clone()
        .unwrap_or_else(|| format!("{run_id}-thread"));
    let message_id = format!("{run_id}-message");
    let turn_start_command_id = format!("{run_id}-turn-start");
    let thread_create_command_id = if continuation.is_none() {
        Some(format!("{run_id}-thread-create"))
    } else {
        None
    };

    if continuation.is_none() {
        let project = {
            let conn = open_state()?;
            load_dispatch_project(&conn, &automation.project_id)?
        };
        {
            let conn = open_state()?;
            mark_run_started(
                &conn,
                run_id,
                &thread_id,
                &message_id,
                thread_create_command_id.as_deref(),
                &turn_start_command_id,
                now,
            )?;
        }
        let mut require_before_worktree_create = || -> Result<(), WsErr> {
            let conn = open_state()?;
            require_run_still_dispatching(
                &conn,
                run_id,
                "Automation run was cancelled before creating the automation worktree.",
            )
        };
        let environment = resolve_thread_environment(
            automation,
            &project,
            &mut require_before_worktree_create,
            runtime,
        )?;
        let still_dispatching = {
            let conn = open_state()?;
            require_run_still_dispatching(
                &conn,
                run_id,
                "Automation run was cancelled before creating the automation thread.",
            )
        };
        if let Err(error) = still_dispatching {
            cleanup_unattached_worktree(
                runtime,
                automation,
                run_id,
                &project,
                &environment,
                "cancelled-before-thread-create",
            );
            return Err(error);
        }
        if let Some(worktree_path) = environment.worktree_path.as_deref()
            && let Some(script) = find_worktree_setup_script(&project.scripts)
            && let Err(error) = runtime.run_worktree_setup_script(&script, worktree_path)
        {
            cleanup_unattached_worktree(
                runtime,
                automation,
                run_id,
                &project,
                &environment,
                "setup-failed",
            );
            return Err(err(format!(
                "Automation worktree setup failed: {}",
                error.0
            )));
        }

        let title = if owns_thread {
            automation.name.clone()
        } else {
            format!("{} - {}", automation.name, now)
        };
        let mut create = json!({
            "type": "thread.create",
            "commandId": thread_create_command_id,
            "threadId": thread_id,
            "projectId": automation.project_id,
            "title": title,
            "createdAt": now,
            "modelSelection": automation.model_selection,
            "runtimeMode": automation.runtime_mode,
            "interactionMode": automation.interaction_mode,
            "envMode": environment.env_mode,
            "branch": nullable_env_value(&environment.branch),
            "worktreePath": nullable_env_value(&environment.worktree_path),
            "associatedWorktreePath": nullable_env_value(&environment.associated_worktree_path),
            "associatedWorktreeBranch": nullable_env_value(&environment.associated_worktree_branch),
            "associatedWorktreeRef": nullable_env_value(&environment.associated_worktree_ref),
        });
        if !owns_thread {
            create["creationSource"] = json!("automation_run");
        }
        if runtime.dispatch_command(&create).is_err() {
            cleanup_unattached_worktree(
                runtime,
                automation,
                run_id,
                &project,
                &environment,
                "thread-create-failed",
            );
            return Err(err("Failed to create automation thread."));
        }
        // A dedicated automation adopts its first thread as the continuation target.
        if owns_thread {
            let conn = open_state()?;
            attach_dedicated_thread_on(&conn, &automation.id, &thread_id, now)
                .map_err(|_| err("Failed to attach the automation thread."))?;
        }
        {
            let conn = open_state()?;
            require_run_still_dispatching(
                &conn,
                run_id,
                "Automation run was cancelled before starting the automation turn.",
            )?;
        }
        let turn = json!({
            "type": "thread.turn.start",
            "commandId": turn_start_command_id,
            "threadId": thread_id,
            "createdAt": now,
            "dispatchMode": "queue",
            "dispatchOrigin": "automation",
            "runtimeMode": automation.runtime_mode,
            "interactionMode": automation.interaction_mode,
            "modelSelection": automation.model_selection,
            "message": {
                "messageId": message_id,
                "text": automation.prompt,
                "attachments": [],
            },
        });
        runtime
            .dispatch_command(&turn)
            .map_err(|_| err("Failed to start automation turn."))?;
        return Ok(());
    }

    {
        let conn = open_state()?;
        mark_run_started(
            &conn,
            run_id,
            &thread_id,
            &message_id,
            None,
            &turn_start_command_id,
            now,
        )?;
        require_run_still_dispatching(
            &conn,
            run_id,
            "Automation run was cancelled before continuing the thread.",
        )?;
    }
    let turn = json!({
        "type": "thread.turn.start",
        "commandId": turn_start_command_id,
        "threadId": thread_id,
        "createdAt": now,
        "dispatchMode": "queue",
        "dispatchOrigin": "automation",
        "runtimeMode": automation.runtime_mode,
        "interactionMode": automation.interaction_mode,
        "modelSelection": automation.model_selection,
        "message": {
            "messageId": message_id,
            "text": automation.prompt,
            "attachments": [],
        },
    });
    runtime
        .dispatch_command(&turn)
        .map_err(|_| err("Failed to continue automation thread."))?;
    Ok(())
}

/// Settle active runs from the state of their turn: completed/failed/
/// interrupted mirror the turn; a run whose turn evidence vanished is
/// interrupted exactly like upstream recovery.
fn reconcile_pass() -> Result<(), WsErr> {
    let now = iso_now();
    let conn = open_state_rw()?;
    reconcile_active_on(&conn, &now)
}

fn reconcile_active_on(conn: &rusqlite::Connection, now: &str) -> Result<(), WsErr> {
    // Adopt turns that have appeared since dispatch: the turn's
    // pending_message_id is the run's derived message id.
    // Message ids are derived as {run_id}-message at dispatch time; manual
    // runs inserted before this executor existed may lack the column, so the
    // linkage falls back to the same derivation instead of requiring the row.
    let _ = conn.execute(
        "UPDATE automation_runs SET turn_id = (
            SELECT turn_id FROM projection_turns
            WHERE pending_message_id = COALESCE(automation_runs.message_id, automation_runs.run_id || '-message')
            ORDER BY row_id DESC LIMIT 1
         ) WHERE status IN ('pending', 'running') AND turn_id IS NULL
           AND NOT (status = 'pending' AND deferred_until IS NOT NULL)
           AND EXISTS (SELECT 1 FROM projection_turns WHERE pending_message_id = COALESCE(automation_runs.message_id, automation_runs.run_id || '-message'))",
        [],
    );
    let active: Vec<(String, Option<String>)> = {
        let mut stmt = conn
            .prepare(
                "SELECT run_id, turn_id FROM automation_runs \
                 WHERE status IN ('pending', 'running') \
                   AND NOT (status = 'pending' AND deferred_until IS NOT NULL) \
                 LIMIT 200",
            )
            .map_err(|e| err(format!("automation reconcile scan: {e}")))?;
        stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })
        .map_err(|e| err(format!("automation reconcile scan: {e}")))?
        .filter_map(|r| r.ok())
        .collect()
    };
    for (run_id, turn_id) in active {
        let Some(turn_id) = turn_id else {
            // Never dispatched a turn: either a crash between insert and
            // dispatch or a dispatch failure. Give the run one full scheduler
            // interval before interrupting, so a slow first pass does not kill
            // a healthy run.
            let age_ms: i64 = conn
                .query_row(
                    "SELECT CAST((julianday('now') - julianday(created_at)) * 86400000 AS INTEGER) FROM automation_runs WHERE run_id = ?1",
                    params![run_id],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            if age_ms > 90_000
                && conn
                    .execute(
                        "UPDATE automation_runs SET status = 'interrupted', finished_at = ?2, updated_at = ?2,
                         error = 'Automation run was interrupted during recovery.' WHERE run_id = ?1",
                        params![run_id, now],
                    )
                    .unwrap_or(0)
                    > 0
            {
                crate::automation::publish_run_upserted_for_id(conn, &run_id);
            }
            continue;
        };
        let state: Option<String> = conn
            .query_row(
                "SELECT state FROM projection_turns WHERE turn_id = ?1 ORDER BY row_id DESC LIMIT 1",
                params![turn_id],
                |r| r.get(0),
            )
            .ok();
        // contract vocabulary (packages/contracts AutomationRunStatus) uses
        // "succeeded"; projection turn state says "completed".
        let terminal = match state.as_deref() {
            Some("completed") => Some("succeeded"),
            Some("failed") | Some("error") => Some("failed"),
            Some("interrupted") => Some("interrupted"),
            _ => None,
        };
        if let Some(status) = terminal {
            let changed = conn
                .execute(
                    "UPDATE automation_runs SET status = ?2, finished_at = ?3, updated_at = ?3 WHERE run_id = ?1",
                    params![run_id, status, now],
                )
                .unwrap_or(0);
            if changed > 0 {
                crate::automation::publish_run_upserted_for_id(conn, &run_id);
                settle_run(conn, &run_id, status, now);
            }
        }
    }
    Ok(())
}

/// Settlement after a run reaches a terminal state. Iteration is already
/// claimed transactionally when the run row is inserted; here failures reset
/// or increment and stop policies disable the definition at their threshold.
fn settle_run(conn: &rusqlite::Connection, run_id: &str, status: &str, now: &str) {
    let def: Option<(
        String,
        i64,
        Option<i64>,
        Option<i64>,
        i64,
        bool,
        Option<String>,
    )> = conn
        .query_row(
            "SELECT a.automation_id, COALESCE(a.consecutive_failure_count,0),
                    a.stop_after_consecutive_failures, a.max_iterations,
                    COALESCE(a.iteration_count,0), a.enabled, a.archived_at
             FROM automation_runs r
             JOIN automation_definitions a ON a.automation_id = r.automation_id
             WHERE r.run_id = ?1",
            params![run_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get::<_, i64>(5)? != 0,
                    r.get(6)?,
                ))
            },
        )
        .ok();
    let Some((automation_id, failures, stop_after, max_iterations, iterations, enabled, archived_at)) =
        def
    else {
        return;
    };
    if !enabled || archived_at.is_some() {
        return;
    }
    if status == "succeeded" {
        if failures != 0 {
            let changed = conn
                .execute(
                    "UPDATE automation_definitions \
                     SET consecutive_failure_count = 0, updated_at = ?2 \
                     WHERE automation_id = ?1 AND enabled = 1 AND archived_at IS NULL \
                       AND consecutive_failure_count <> 0",
                    params![automation_id, now],
                )
                .unwrap_or(0);
            if changed > 0 {
                crate::automation::publish_definition_upserted_for_id(conn, &automation_id);
            }
        }
        if max_iterations.is_some_and(|max| max > 0 && iterations >= max) {
            let changed = conn
                .execute(
                    "UPDATE automation_definitions \
                     SET enabled = 0, next_run_at = NULL, disabled_reason = 'max-iterations', \
                         disabled_at = ?2, updated_at = ?2 \
                     WHERE automation_id = ?1 AND enabled = 1 AND archived_at IS NULL",
                    params![automation_id, now],
                )
                .unwrap_or(0);
            if changed > 0 {
                crate::automation::publish_definition_upserted_for_id(conn, &automation_id);
                eprintln!("automation {} disabled: max-iterations", automation_id);
            }
        }
        return;
    }
    if status != "failed" {
        return;
    }
    let new_failures = failures + 1;
    let auto_disabled = stop_after.is_some_and(|stop| stop > 0 && new_failures >= stop);
    let _ = conn.execute(
        "UPDATE automation_definitions \
         SET consecutive_failure_count = ?2, updated_at = ?3 \
         WHERE automation_id = ?1 AND enabled = 1 AND archived_at IS NULL",
        params![automation_id, new_failures, now],
    );
    if auto_disabled {
        let changed = conn
            .execute(
                "UPDATE automation_definitions \
                 SET enabled = 0, next_run_at = NULL, disabled_reason = 'failures', \
                     disabled_at = ?2, updated_at = ?2 \
                 WHERE automation_id = ?1 AND enabled = 1 AND archived_at IS NULL",
                params![automation_id, now],
            )
            .unwrap_or(0);
        if changed > 0 {
            crate::automation::publish_definition_upserted_for_id(conn, &automation_id);
        }
        eprintln!("automation {} disabled: failures", automation_id);
    } else if max_iterations.is_some_and(|max| max > 0 && iterations >= max) {
        let changed = conn
            .execute(
                "UPDATE automation_definitions \
                 SET enabled = 0, next_run_at = NULL, disabled_reason = 'max-iterations', \
                     disabled_at = ?2, updated_at = ?2 \
                 WHERE automation_id = ?1 AND enabled = 1 AND archived_at IS NULL",
                params![automation_id, now],
            )
            .unwrap_or(0);
        if changed > 0 {
            crate::automation::publish_definition_upserted_for_id(conn, &automation_id);
        }
        eprintln!("automation {} disabled: max-iterations", automation_id);
    }
}

fn normalize_reason(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        "No reason given.".to_string()
    } else {
        trimmed.chars().take(1_000).collect()
    }
}

fn normalize_summary_value(value: &str) -> Value {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        Value::Null
    } else {
        json!(trimmed.chars().take(2_000).collect::<String>())
    }
}

fn clamp_confidence(value: f64) -> f64 {
    if !value.is_finite() {
        0.0
    } else {
        value.clamp(0.0, 1.0)
    }
}

fn failed_evaluation(reason: &str) -> Value {
    json!({
        "stopMatched": false,
        "confidence": 0.0,
        "reason": normalize_reason(reason),
    })
}

fn stale_evaluation(raw: &Value) -> Value {
    let mut evaluation = raw.clone();
    if let Some(map) = evaluation.as_object_mut() {
        map.insert("stopMatched".into(), json!(false));
        map.insert(
            "reason".into(),
            json!(normalize_reason(
                "Stop check ignored because the automation changed before evaluation finished."
            )),
        );
    }
    evaluation
}

fn same_ai_completion_policy(left: &Value, right: &Value) -> bool {
    left.get("type").and_then(Value::as_str) == Some("ai-evaluated")
        && right.get("type").and_then(Value::as_str) == Some("ai-evaluated")
        && left.get("stopWhen").and_then(Value::as_str)
            == right.get("stopWhen").and_then(Value::as_str)
        && left.get("confidenceThreshold").and_then(Value::as_f64)
            == right.get("confidenceThreshold").and_then(Value::as_f64)
}

const AUTOMATION_COMPLETION_EVALUATION_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(30_000);
/// Upstream `AUTOMATION_COMPLETION_EVALUATION_WORKERS` and
/// `AUTOMATION_COMPLETION_EVALUATION_QUEUE_CAPACITY`.
const AUTOMATION_COMPLETION_EVALUATION_WORKERS: usize = 2;
const AUTOMATION_COMPLETION_EVALUATION_QUEUE_CAPACITY: usize = 100;
const AUTOMATION_COMPLETION_EVALUATION_SCAN_LIMIT: i64 = 100;

/// Upstream `GIT_TEXT_GENERATION_PROVIDERS`.
const GIT_TEXT_GENERATION_PROVIDERS: &[&str] = &["codex", "claudeAgent", "cursor", "opencode", "droid"];

fn has_dedicated_text_generation_provider(provider: Option<&str>) -> bool {
    provider.is_some_and(|provider| GIT_TEXT_GENERATION_PROVIDERS.contains(&provider))
}

fn trimmed_json_str<'a>(value: Option<&'a Value>) -> Option<&'a str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn resolve_model_selection_instance_id(selection: Option<&Value>) -> String {
    trimmed_json_str(selection.and_then(|selection| selection.get("instanceId")))
        .or_else(|| trimmed_json_str(selection.and_then(|selection| selection.get("provider"))))
        .unwrap_or("codex")
        .to_string()
}

fn resolve_enabled_provider_instance(
    settings: &Value,
    instance_id: &str,
) -> Option<crate::provider_instances::ResolvedInstance> {
    crate::provider_instances::resolve_instance(settings, Some(instance_id), None)
        .filter(|instance| instance.enabled)
}

fn config_trim(config: &Value, key: &str) -> Option<String> {
    config
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn normalized_binary_path_override(driver: &str, value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let default_binary = match driver {
        "codex" => "codex",
        "claudeAgent" => "claude",
        "cursor" => "cursor-agent",
        "devin" => "devin",
        "antigravity" => "agy",
        "grok" => "grok",
        "droid" => "droid",
        "opencode" => "opencode",
        "pi" => "pi",
        "omp" => "omp",
        _ => "",
    };
    (trimmed != default_binary).then(|| trimmed.to_string())
}

fn provider_environment_option(
    instance: &crate::provider_instances::ResolvedInstance,
) -> Option<Value> {
    let profile_dir = config_trim(&instance.config, "profileDir").unwrap_or_default();
    let mut map = Map::new();
    for (key, value) in &instance.environment {
        map.insert(key.clone(), json!(value));
    }
    for (key, value) in
        crate::provider_instances::profile_directory_environment(&instance.driver, &profile_dir)
    {
        map.insert(key, json!(value));
    }
    (instance.has_environment || !map.is_empty()).then_some(Value::Object(map))
}

/// Upstream `providerStartOptionsFromInstance` reduced to the JSON contract
/// shape consumed by the text-generation payload.
fn provider_start_options_from_instance(
    instance: &crate::provider_instances::ResolvedInstance,
) -> Option<Value> {
    let config = &instance.config;
    let profile_dir = config_trim(config, "profileDir").unwrap_or_default();
    let environment = provider_environment_option(instance);
    let binary_path = normalized_binary_path_override(
        &instance.driver,
        config.get("binaryPath").and_then(Value::as_str),
    );
    let mut fields = Map::new();
    match instance.driver.as_str() {
        "codex" => {
            let home_path = config_trim(config, "homePath")
                .or_else(|| (!profile_dir.is_empty()).then(|| profile_dir.clone()));
            let shadow_home_path = config_trim(config, "shadowHomePath");
            let account_id = config_trim(config, "accountId").or_else(|| {
                if instance.is_default || shadow_home_path.is_some() {
                    None
                } else {
                    Some(instance.instance_id.clone())
                }
            });
            if let Some(environment) = environment {
                fields.insert("environment".to_string(), environment);
            }
            if let Some(binary_path) = binary_path {
                fields.insert("binaryPath".to_string(), json!(binary_path));
            }
            if let Some(home_path) = home_path {
                fields.insert("homePath".to_string(), json!(home_path));
            }
            if let Some(shadow_home_path) = shadow_home_path {
                fields.insert("shadowHomePath".to_string(), json!(shadow_home_path));
            }
            if let Some(account_id) = account_id {
                fields.insert("accountId".to_string(), json!(account_id));
            }
        }
        "claudeAgent" => {
            let home_path = config_trim(config, "homePath");
            let config_dir = config_trim(config, "configDir")
                .or_else(|| (!profile_dir.is_empty()).then(|| profile_dir.clone()));
            let secure_storage_dir = config_trim(config, "secureStorageDir");
            let claude_environment = if config_dir.is_some() || secure_storage_dir.is_some() {
                let mut map = environment
                    .as_ref()
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                if let Some(config_dir) = config_dir {
                    map.insert("CLAUDE_CONFIG_DIR".to_string(), json!(config_dir));
                }
                if let Some(secure_storage_dir) = secure_storage_dir {
                    map.insert(
                        "CLAUDE_SECURESTORAGE_CONFIG_DIR".to_string(),
                        json!(secure_storage_dir),
                    );
                }
                Some(Value::Object(map))
            } else {
                environment
            };
            if let Some(environment) = claude_environment {
                fields.insert("environment".to_string(), environment);
            }
            if let Some(binary_path) = binary_path {
                fields.insert("binaryPath".to_string(), json!(binary_path));
            }
            if let Some(home_path) = home_path {
                fields.insert("homePath".to_string(), json!(home_path));
            }
        }
        "cursor" => {
            if let Some(environment) = environment {
                fields.insert("environment".to_string(), environment);
            }
            if let Some(binary_path) = binary_path {
                fields.insert("binaryPath".to_string(), json!(binary_path));
            }
            if let Some(api_endpoint) = config_trim(config, "apiEndpoint") {
                fields.insert("apiEndpoint".to_string(), json!(api_endpoint));
            }
        }
        "devin" | "antigravity" | "grok" | "droid" => {
            if let Some(environment) = environment {
                fields.insert("environment".to_string(), environment);
            }
            if let Some(binary_path) = binary_path {
                fields.insert("binaryPath".to_string(), json!(binary_path));
            }
        }
        "opencode" => {
            if let Some(environment) = environment {
                fields.insert("environment".to_string(), environment);
            }
            if let Some(binary_path) = binary_path {
                fields.insert("binaryPath".to_string(), json!(binary_path));
            }
            if let Some(server_url) = config_trim(config, "serverUrl") {
                fields.insert("serverUrl".to_string(), json!(server_url));
            }
            if let Some(server_password) = config_trim(config, "serverPassword") {
                fields.insert("serverPassword".to_string(), json!(server_password));
            }
            if config.get("experimentalWebSockets").and_then(Value::as_bool) == Some(true) {
                fields.insert("experimentalWebSockets".to_string(), json!(true));
            }
        }
        "pi" | "omp" => {
            let agent_dir = config_trim(config, "agentDir")
                .or_else(|| (!profile_dir.is_empty()).then(|| profile_dir.clone()));
            if let Some(environment) = environment {
                fields.insert("environment".to_string(), environment);
            }
            if let Some(binary_path) = binary_path {
                fields.insert("binaryPath".to_string(), json!(binary_path));
            }
            if let Some(agent_dir) = agent_dir {
                fields.insert("agentDir".to_string(), json!(agent_dir));
            }
        }
        _ => {
            if let Some(environment) = environment {
                fields.insert("environment".to_string(), environment);
            }
            if let Some(binary_path) = binary_path {
                fields.insert("binaryPath".to_string(), json!(binary_path));
            }
        }
    }
    if fields.is_empty() {
        None
    } else {
        let mut provider = Map::new();
        provider.insert(instance.driver.clone(), Value::Object(fields));
        Some(Value::Object(provider))
    }
}

fn merge_provider_start_options(
    base: Option<&Value>,
    overlay: Option<&Value>,
) -> Option<Value> {
    match (base, overlay) {
        (None, None) => None,
        (Some(base), None) => Some(base.clone()),
        (None, Some(overlay)) => Some(overlay.clone()),
        (Some(base), Some(overlay)) => {
            let base_obj = base.as_object();
            let overlay_obj = overlay.as_object();
            let mut merged = Map::new();
            for provider in crate::provider_instances::BUILT_IN_PROVIDER_KINDS {
                let base_options = base_obj
                    .and_then(|map| map.get(*provider))
                    .and_then(Value::as_object);
                let overlay_options = overlay_obj
                    .and_then(|map| map.get(*provider))
                    .and_then(Value::as_object);
                if base_options.is_none() && overlay_options.is_none() {
                    continue;
                }
                let mut options = Map::new();
                if let Some(base_options) = base_options {
                    for (key, value) in base_options {
                        options.insert(key.clone(), value.clone());
                    }
                }
                if let Some(overlay_options) = overlay_options {
                    for (key, value) in overlay_options {
                        options.insert(key.clone(), value.clone());
                    }
                }
                merged.insert((*provider).to_string(), Value::Object(options));
            }
            Some(Value::Object(merged))
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct CompletionTextGenerationInput {
    model_selection: Option<Value>,
    provider_options: Option<Value>,
    codex_home_path: Option<String>,
}

/// Upstream `resolveTextGenerationInputForSelection`.
fn resolve_text_generation_input_for_selection(
    selection: &Value,
    provider_options: Option<&Value>,
    resolved_provider: &str,
) -> Option<CompletionTextGenerationInput> {
    if !selection.is_object() {
        return None;
    }
    let provider = selection
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("");
    let routed_selection = if resolved_provider != provider {
        let mut routed = Map::new();
        routed.insert("provider".to_string(), json!(resolved_provider));
        if let Some(instance_id) = selection.get("instanceId").filter(|value| !value.is_null()) {
            routed.insert("instanceId".to_string(), instance_id.clone());
        }
        if let Some(model) = selection.get("model") {
            routed.insert("model".to_string(), model.clone());
        }
        Value::Object(routed)
    } else {
        selection.clone()
    };
    let routed_provider = routed_selection
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !has_dedicated_text_generation_provider(Some(routed_provider)) {
        return None;
    }
    let codex_home_path = if routed_provider == "codex" {
        provider_options
            .and_then(|options| options.pointer("/codex/homePath"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    } else {
        None
    };
    Some(CompletionTextGenerationInput {
        model_selection: Some(routed_selection),
        provider_options: provider_options.cloned(),
        codex_home_path,
    })
}

/// ProviderTextGeneration's second routing pass: resolve the selected live
/// instance, rewrite provider/instanceId, and merge instance start options.
fn finalize_completion_text_generation_input(
    mut input: CompletionTextGenerationInput,
    settings: &Value,
) -> CompletionTextGenerationInput {
    let Some(selection) = input.model_selection.clone() else {
        return input;
    };
    let selected_instance_id = resolve_model_selection_instance_id(Some(&selection));
    let Some(instance) = resolve_enabled_provider_instance(settings, &selected_instance_id) else {
        return input;
    };
    if let Some(routed) = selection.as_object() {
        let mut routed = routed.clone();
        routed.insert("provider".to_string(), json!(instance.driver));
        routed.insert("instanceId".to_string(), json!(instance.instance_id));
        input.model_selection = Some(Value::Object(routed));
    }
    let instance_options = provider_start_options_from_instance(&instance);
    input.provider_options =
        merge_provider_start_options(input.provider_options.as_ref(), instance_options.as_ref());
    let provider = input
        .model_selection
        .as_ref()
        .and_then(|selection| selection.get("provider"))
        .and_then(Value::as_str);
    input.codex_home_path = if provider == Some("codex") {
        input
            .provider_options
            .as_ref()
            .and_then(|options| options.pointer("/codex/homePath"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    } else {
        None
    };
    input
}

/// Upstream `resolveAutomationCompletionTextGenerationInputForSettings`.
fn resolve_completion_text_generation_input(
    definition_model_selection: Option<&Value>,
    definition_provider_options: Option<&Value>,
    settings: &Value,
) -> CompletionTextGenerationInput {
    let direct_selection = definition_model_selection.filter(|value| value.is_object());
    let direct_instance = direct_selection.and_then(|selection| {
        let instance_id = resolve_model_selection_instance_id(Some(selection));
        resolve_enabled_provider_instance(settings, &instance_id)
    });
    let direct_provider_options = if direct_selection.is_some() {
        direct_instance
            .as_ref()
            .and_then(provider_start_options_from_instance)
    } else {
        definition_provider_options
            .filter(|value| value.is_object())
            .cloned()
    };
    if let (Some(selection), Some(instance)) = (direct_selection, direct_instance.as_ref())
        && let Some(input) = resolve_text_generation_input_for_selection(
            selection,
            direct_provider_options.as_ref(),
            &instance.driver,
        )
    {
        return finalize_completion_text_generation_input(input, settings);
    }

    let fallback_selection = settings
        .get("textGenerationModelSelection")
        .filter(|value| value.is_object());
    let fallback_instance_id = resolve_model_selection_instance_id(fallback_selection);
    let Some(fallback_instance) = resolve_enabled_provider_instance(settings, &fallback_instance_id)
    else {
        return CompletionTextGenerationInput::default();
    };
    let fallback_provider_options = provider_start_options_from_instance(&fallback_instance);
    match fallback_selection.and_then(|selection| {
        resolve_text_generation_input_for_selection(
            selection,
            fallback_provider_options.as_ref(),
            &fallback_instance.driver,
        )
    }) {
        Some(input) => finalize_completion_text_generation_input(input, settings),
        None => CompletionTextGenerationInput::default(),
    }
}

/// Upstream `completionEvaluationProviderDisabledReason`: returns `Some` when
/// neither the automation selection nor the router fallback resolves to a
/// usable text-generation provider. Stop evaluation then defers instead of
/// recording a failed check.
fn completion_evaluation_provider_disabled_reason(
    definition_model_selection: Option<&Value>,
    settings: &Value,
) -> Option<String> {
    let direct_selection = definition_model_selection.filter(|value| value.is_object());
    if let Some(selection) = direct_selection {
        let instance_id = resolve_model_selection_instance_id(Some(selection));
        if let Some(instance) = resolve_enabled_provider_instance(settings, &instance_id) {
            let options = provider_start_options_from_instance(&instance);
            if resolve_text_generation_input_for_selection(
                selection,
                options.as_ref(),
                &instance.driver,
            )
            .is_some()
            {
                return None;
            }
        }
    }
    let fallback_selection = settings
        .get("textGenerationModelSelection")
        .filter(|value| value.is_object());
    let fallback_instance_id = resolve_model_selection_instance_id(fallback_selection);
    if let Some(instance) = resolve_enabled_provider_instance(settings, &fallback_instance_id) {
        let options = provider_start_options_from_instance(&instance);
        if fallback_selection
            .and_then(|selection| {
                resolve_text_generation_input_for_selection(
                    selection,
                    options.as_ref(),
                    &instance.driver,
                )
            })
            .is_some()
        {
            return None;
        }
    }
    let fallback_provider = trimmed_json_str(
        fallback_selection.and_then(|selection| selection.get("provider")),
    );
    let instance_id = if has_dedicated_text_generation_provider(fallback_provider) {
        fallback_instance_id
    } else {
        "codex".to_string()
    };
    crate::automation::provider_instance_unavailable_reason(settings, &instance_id)
}

fn completion_evaluation_payload(input: &CompletionTextGenerationInput) -> Value {
    let provider = input
        .model_selection
        .as_ref()
        .and_then(|selection| selection.get("provider"))
        .and_then(Value::as_str);
    if provider == Some("claudeAgent") {
        let mut payload = json!({
            "textGenerationModelSelection": input
                .model_selection
                .clone()
                .unwrap_or(Value::Null),
        });
        if let Some(provider_options) = &input.provider_options {
            payload["providerOptions"] = provider_options.clone();
        }
        payload
    } else {
        // Transitional Rune fallback: non-Claude text-generation backends are
        // not ported yet, so keep the historical Claude path when resolution
        // lands on another provider or an empty router input.
        json!({})
    }
}

#[derive(Debug, PartialEq)]
enum CompletionEvaluationAttempt {
    Evaluated(Value),
    TimedOut,
    Failed(String),
}

fn run_completion_evaluation_textgen(
    input: &CompletionTextGenerationInput,
    prompt: &str,
    schema: &Value,
) -> CompletionEvaluationAttempt {
    let payload = completion_evaluation_payload(input);
    match crate::textgen::claude_json_generate_with_payload_timeout(
        prompt,
        schema,
        &payload,
        AUTOMATION_COMPLETION_EVALUATION_TIMEOUT,
    ) {
        Ok(value) => CompletionEvaluationAttempt::Evaluated(value),
        Err(error) if crate::textgen::is_claude_textgen_timeout(&error) => {
            CompletionEvaluationAttempt::TimedOut
        }
        Err(error) => CompletionEvaluationAttempt::Failed(error.0),
    }
}

fn record_completion_evaluation(
    conn: &rusqlite::Connection,
    run_id: &str,
    evaluation: &Value,
    matched: bool,
    summary: Option<&str>,
    severity: Option<&str>,
    now: &str,
) -> Result<(), WsErr> {
    let existing: Option<Option<String>> = conn
        .query_row(
            "SELECT result_json FROM automation_runs WHERE run_id = ?1",
            params![run_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| err(format!("Failed to update automation run result. {e}")))?;
    let mut base: Map<String, Value> = existing
        .flatten()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_else(|| {
            Map::from_iter([
                ("outcome".into(), json!("unknown")),
                ("summary".into(), Value::Null),
                ("unread".into(), json!(true)),
                ("archivedAt".into(), Value::Null),
            ])
        });
    base.entry("outcome".to_string())
        .or_insert_with(|| json!("unknown"));
    base.entry("summary".to_string())
        .or_insert(Value::Null);
    base.entry("unread".to_string())
        .or_insert_with(|| json!(true));
    base.entry("archivedAt".to_string())
        .or_insert(Value::Null);
    let reason = evaluation
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    if matched {
        base.insert("outcome".into(), json!("no-findings"));
        base.insert(
            "summary".into(),
            normalize_summary_value(&format!("Stopped: {reason}")),
        );
        base.insert("severity".into(), json!("info"));
    } else {
        let summary_text = summary.unwrap_or(reason);
        base.insert("summary".into(), normalize_summary_value(summary_text));
        if let Some(severity) = severity {
            base.insert("severity".into(), json!(severity));
        }
    }
    base.insert("completionEvaluation".into(), evaluation.clone());
    let changed = conn
        .execute(
            "UPDATE automation_runs SET result_json = ?2, updated_at = ?3 WHERE run_id = ?1",
            params![run_id, Value::Object(base).to_string(), now],
        )
        .map_err(|e| err(format!("Failed to update automation run result. {e}")))?;
    if changed > 0 {
        crate::automation::publish_run_upserted_for_id(conn, run_id);
    }
    Ok(())
}

#[derive(Clone)]
struct PendingCompletionRun {
    run_id: String,
    automation_id: String,
    thread_id: Option<String>,
    turn_id: Option<String>,
    message_id: Option<String>,
    name: String,
    prompt: String,
    policy: Value,
    original_updated_at: String,
    model_selection: Option<Value>,
    provider_options: Option<Value>,
}

#[derive(Debug, PartialEq)]
enum CompletionEvaluationEnqueueOutcome {
    Duplicate,
    Full {
        automation_id: String,
        run_id: String,
    },
    Queued,
}

struct CompletionEvaluationQueueState {
    capacity: usize,
    queued_run_ids: HashSet<String>,
    ready: VecDeque<PendingCompletionRun>,
}

/// Upstream `completionEvaluationQueue` + `queuedCompletionEvaluationRunIds`:
/// bounded admission tracks both queued and in-flight run ids so duplicates
/// are dropped and capacity overflow is rediscovered from the durable SQLite
/// backlog once a worker frees a slot.
struct CompletionEvaluationQueue {
    state: Mutex<CompletionEvaluationQueueState>,
    notify: tokio::sync::Notify,
}

impl CompletionEvaluationQueue {
    fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(CompletionEvaluationQueueState {
                capacity,
                queued_run_ids: HashSet::new(),
                ready: VecDeque::new(),
            }),
            notify: tokio::sync::Notify::new(),
        }
    }

    fn admit(&self, run: PendingCompletionRun) -> CompletionEvaluationEnqueueOutcome {
        let mut state = self.state.lock().unwrap();
        if state.queued_run_ids.contains(&run.run_id) {
            return CompletionEvaluationEnqueueOutcome::Duplicate;
        }
        if state.queued_run_ids.len() >= state.capacity {
            return CompletionEvaluationEnqueueOutcome::Full {
                automation_id: run.automation_id,
                run_id: run.run_id,
            };
        }
        state.queued_run_ids.insert(run.run_id.clone());
        state.ready.push_back(run);
        drop(state);
        self.notify.notify_one();
        CompletionEvaluationEnqueueOutcome::Queued
    }

    fn is_queued(&self, run_id: &str) -> bool {
        self.state.lock().unwrap().queued_run_ids.contains(run_id)
    }

    fn finish(&self, run_id: &str) {
        self.state.lock().unwrap().queued_run_ids.remove(run_id);
    }

    #[cfg(test)]
    fn queued_count(&self) -> usize {
        self.state.lock().unwrap().queued_run_ids.len()
    }

    fn take_ready(&self) -> Option<PendingCompletionRun> {
        self.state.lock().unwrap().ready.pop_front()
    }

    async fn take(&self) -> PendingCompletionRun {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(run) = self.take_ready() {
                return run;
            }
            notified.await;
        }
    }
}

#[derive(Debug, PartialEq)]
enum CompletionEvaluationDisposition {
    Evaluated,
    Deferred,
}

fn list_pending_completion_runs(
    conn: &rusqlite::Connection,
    limit: i64,
) -> Result<Vec<PendingCompletionRun>, WsErr> {
    let mut stmt = conn
        .prepare(
            "SELECT runs.run_id, runs.automation_id, runs.thread_id, runs.turn_id, \
                    runs.message_id, definitions.name, definitions.prompt, \
                    COALESCE(definitions.completion_policy_json, '{\"type\":\"none\"}'), \
                    COALESCE(definitions.updated_at, definitions.created_at, ''), \
                    definitions.model_selection_json, definitions.provider_options_json \
             FROM automation_runs runs \
             INNER JOIN automation_definitions definitions \
               ON definitions.automation_id = runs.automation_id \
             WHERE runs.status = 'succeeded' \
               AND definitions.enabled = 1 \
               AND definitions.archived_at IS NULL \
               AND json_extract(COALESCE(definitions.completion_policy_json, '{\"type\":\"none\"}'), '$.type') = 'ai-evaluated' \
               AND ( \
                 EXISTS ( \
                   SELECT 1 FROM automation_pending_completion_evaluations pending \
                   WHERE pending.run_id = runs.run_id \
                 ) \
                 OR ( \
                   runs.finished_at IS NOT NULL \
                   AND ( \
                     json_extract(runs.permission_snapshot_json, '$.completionPolicyVersion') = \
                       definitions.completion_policy_version \
                     OR ( \
                       json_type(runs.permission_snapshot_json, '$.completionPolicyVersion') IS NULL \
                       AND COALESCE(runs.started_at, runs.created_at) > \
                         COALESCE( \
                           definitions.completion_policy_updated_at, \
                           definitions.updated_at, \
                           definitions.created_at, \
                           '1970-01-01T00:00:00.000Z' \
                         ) \
                     ) \
                   ) \
                 ) \
               ) \
               AND ( \
                 runs.result_json IS NULL \
                 OR json_type(runs.result_json, '$.completionEvaluation') IS NULL \
               ) \
             ORDER BY runs.finished_at ASC, runs.run_id ASC \
             LIMIT ?1",
        )
        .map_err(|e| err(format!("Failed to list pending stop evaluations. {e}")))?;
    let rows = stmt
        .query_map(params![limit], |row| {
            let policy_json: String = row.get(7)?;
            let model_selection_json: Option<String> = row.get(9)?;
            let provider_options_json: Option<String> = row.get(10)?;
            Ok(PendingCompletionRun {
                run_id: row.get(0)?,
                automation_id: row.get(1)?,
                thread_id: row.get(2)?,
                turn_id: row.get(3)?,
                message_id: row.get(4)?,
                name: row.get(5)?,
                prompt: row.get(6)?,
                policy: serde_json::from_str(&policy_json)
                    .unwrap_or_else(|_| json!({"type": "none"})),
                original_updated_at: row.get(8)?,
                model_selection: model_selection_json
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                    .filter(|value| value.is_object()),
                provider_options: provider_options_json
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                    .filter(|value| value.is_object()),
            })
        })
        .map_err(|e| err(format!("Failed to list pending stop evaluations. {e}")))?;
    Ok(rows.filter_map(|row| row.ok()).collect())
}

fn enqueue_pending_completion_evaluations_with(
    conn: &rusqlite::Connection,
    queue: &CompletionEvaluationQueue,
    settings: &Value,
) -> Result<(), WsErr> {
    let pending = list_pending_completion_runs(conn, AUTOMATION_COMPLETION_EVALUATION_SCAN_LIMIT)?;
    for run in pending {
        if queue.is_queued(&run.run_id) {
            continue;
        }
        if completion_evaluation_provider_disabled_reason(run.model_selection.as_ref(), settings)
            .is_some()
        {
            continue;
        }
        match queue.admit(run) {
            CompletionEvaluationEnqueueOutcome::Duplicate => {}
            CompletionEvaluationEnqueueOutcome::Queued => {}
            CompletionEvaluationEnqueueOutcome::Full {
                automation_id,
                run_id,
            } => {
                eprintln!(
                    "automation completion evaluation queue at capacity ({}): automation={} run={}",
                    AUTOMATION_COMPLETION_EVALUATION_QUEUE_CAPACITY,
                    automation_id,
                    run_id
                );
            }
        }
    }
    Ok(())
}

fn enqueue_pending_completion_evaluations(
    queue: &CompletionEvaluationQueue,
) -> Result<(), WsErr> {
    let settings = crate::server_settings::current();
    let conn = open_state_rw()?;
    enqueue_pending_completion_evaluations_with(&conn, queue, &settings)
}

fn enqueue_pending_completion_evaluations_pass(queue: &CompletionEvaluationQueue) {
    if let Err(error) = enqueue_pending_completion_evaluations(queue) {
        eprintln!(
            "automation pending stop evaluations could not be queued: {}",
            error.0
        );
    }
}

fn settings_without_new_thread_defaults(settings: &Value) -> Value {
    let mut comparable = settings.clone();
    if let Some(object) = comparable.as_object_mut() {
        object.remove("newThreadDefaults");
    }
    comparable
}

fn process_completion_evaluation_job_with<F>(
    conn: &rusqlite::Connection,
    run: &PendingCompletionRun,
    now: &str,
    settings: &Value,
    evaluate: &mut F,
) -> Option<CompletionEvaluationDisposition>
where
    F: FnMut(&CompletionTextGenerationInput, &str, &Value) -> CompletionEvaluationAttempt,
{
    if run.policy.get("type").and_then(Value::as_str) != Some("ai-evaluated") {
        return None;
    }
    let stop_when = run.policy.get("stopWhen").and_then(Value::as_str)?;
    let threshold = run
        .policy
        .get("confidenceThreshold")
        .and_then(Value::as_f64)
        .unwrap_or(1.0);
    Some(evaluate_pending_completion(
        conn,
        run,
        stop_when,
        threshold,
        now,
        settings,
        evaluate,
    ))
}

fn process_completion_evaluation_job(
    conn: &rusqlite::Connection,
    run: &PendingCompletionRun,
    now: &str,
    settings: &Value,
) -> Option<CompletionEvaluationDisposition> {
    process_completion_evaluation_job_with(conn, run, now, settings, &mut |input, prompt, schema| {
        run_completion_evaluation_textgen(input, prompt, schema)
    })
}

#[cfg(test)]
fn process_pending_completion_evaluations_with<F>(
    conn: &rusqlite::Connection,
    now: &str,
    settings: &Value,
    evaluate: &mut F,
) -> Result<usize, WsErr>
where
    F: FnMut(&CompletionTextGenerationInput, &str, &Value) -> CompletionEvaluationAttempt,
{
    let pending = list_pending_completion_runs(conn, AUTOMATION_COMPLETION_EVALUATION_SCAN_LIMIT)?;
    let mut completed = 0;
    for run in pending {
        if process_completion_evaluation_job_with(conn, &run, now, settings, evaluate)
            == Some(CompletionEvaluationDisposition::Evaluated)
        {
            completed += 1;
        }
    }
    Ok(completed)
}

#[cfg(test)]
fn process_pending_completion_evaluations(
    conn: &rusqlite::Connection,
    now: &str,
) -> Result<usize, WsErr> {
    let settings = crate::server_settings::current();
    process_pending_completion_evaluations_with(conn, now, &settings, &mut |input, prompt, schema| {
        run_completion_evaluation_textgen(input, prompt, schema)
    })
}

fn spawn_completion_evaluation_worker(queue: Arc<CompletionEvaluationQueue>) {
    tokio::spawn(async move {
        loop {
            let run = queue.take().await;
            let run_id = run.run_id.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                let conn = open_state_rw()?;
                let now = iso_now();
                let settings = crate::server_settings::current();
                Ok::<Option<CompletionEvaluationDisposition>, WsErr>(
                    process_completion_evaluation_job(&conn, &run, &now, &settings),
                )
            })
            .await;
            queue.finish(&run_id);
            match outcome {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    eprintln!(
                        "automation completion evaluation worker failed: {}",
                        error.0
                    );
                }
                Err(error) => {
                    eprintln!("automation completion evaluation worker failed: {error}");
                }
            }
            if let Err(error) = enqueue_pending_completion_evaluations(&queue) {
                eprintln!(
                    "automation pending stop evaluations could not be requeued: {}",
                    error.0
                );
            }
        }
    });
}
fn completion_policy_still_current(
    conn: &rusqlite::Connection,
    automation_id: &str,
    expected_updated_at: &str,
    policy: &Value,
) -> bool {
    let current: Option<(String, bool, Option<String>, Value)> = conn
        .query_row(
            "SELECT COALESCE(updated_at, created_at, ''), enabled, archived_at, \
                    COALESCE(completion_policy_json, '{\"type\":\"none\"}') \
             FROM automation_definitions WHERE automation_id = ?1",
            params![automation_id],
            |row| {
                let policy_json: String = row.get(3)?;
                Ok((
                    row.get(0)?,
                    row.get::<_, i64>(1)? != 0,
                    row.get(2)?,
                    serde_json::from_str::<Value>(&policy_json)
                        .unwrap_or_else(|_| json!({"type": "none"})),
                ))
            },
        )
        .optional()
        .ok()
        .flatten();
    current.is_some_and(|(updated_at, enabled, archived_at, current_policy)| {
        updated_at == expected_updated_at
            && enabled
            && archived_at.is_none()
            && same_ai_completion_policy(&current_policy, policy)
    })
}

fn evaluate_pending_completion<F>(
    conn: &rusqlite::Connection,
    run: &PendingCompletionRun,
    stop_when: &str,
    threshold: f64,
    now: &str,
    settings: &Value,
    evaluate: &mut F,
) -> CompletionEvaluationDisposition
where
    F: FnMut(&CompletionTextGenerationInput, &str, &Value) -> CompletionEvaluationAttempt,
{
    let model_selection = run.model_selection.as_ref();
    if completion_evaluation_provider_disabled_reason(model_selection, settings).is_some() {
        // Provider-disabled stop checks stay pending so heartbeats defer and
        // retry once settings make a text-generation provider usable again.
        return CompletionEvaluationDisposition::Deferred;
    }
    let Some(thread_id) = run.thread_id.as_deref().filter(|value| !value.is_empty()) else {
        let reason = "Stop check skipped because the automation run has no target thread.";
        let evaluation = failed_evaluation(reason);
        let _ = record_completion_evaluation(
            conn,
            &run.run_id,
            &evaluation,
            false,
            Some(reason),
            Some("warning"),
            now,
        );
        return CompletionEvaluationDisposition::Evaluated;
    };
    let thread_exists: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM projection_threads \
             WHERE thread_id = ?1 AND deleted_at IS NULL)",
            params![thread_id],
            |row| row.get::<_, i64>(0),
        )
        .map(|value| value != 0)
        .unwrap_or(false);
    if !thread_exists {
        let reason = "Stop check skipped because the target thread could not be found.";
        let evaluation = failed_evaluation(reason);
        let _ = record_completion_evaluation(
            conn,
            &run.run_id,
            &evaluation,
            false,
            Some(reason),
            Some("warning"),
            now,
        );
        return CompletionEvaluationDisposition::Evaluated;
    }
    let messages: Vec<(String, String, String)> = {
        let mut stmt = match conn.prepare(
            "SELECT message_id, role, text FROM projection_thread_messages \
             WHERE thread_id = ?1 \
               AND ((?2 IS NOT NULL AND message_id = ?2) \
                 OR (?3 IS NOT NULL AND turn_id = ?3)) \
             ORDER BY created_at ASC, message_id ASC",
        ) {
            Ok(stmt) => stmt,
            Err(_) => return CompletionEvaluationDisposition::Evaluated,
        };
        let rows = stmt.query_map(
            params![thread_id, run.message_id, run.turn_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)),
        );
        match rows {
            Ok(rows) => rows.filter_map(|row| row.ok()).collect(),
            Err(_) => Vec::new(),
        }
    };
    let user_msg = run
        .message_id
        .as_deref()
        .and_then(|message_id| {
            messages
                .iter()
                .find(|(id, _, _)| id == message_id)
                .map(|(_, _, text)| text.clone())
        })
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| run.prompt.clone());
    let assistant_messages: Vec<String> = messages
        .iter()
        .filter(|(_, role, _)| role == "assistant")
        .map(|(_, _, text)| text.clone())
        .collect();
    let assistant_text = if assistant_messages.is_empty() {
        "(no assistant output)".to_string()
    } else {
        assistant_messages.join("\n\n")
    };
    let recent: Vec<&(String, String, String)> = messages.iter().rev().take(8).collect();
    let context = if recent.is_empty() {
        "(no run-scoped thread context)".to_string()
    } else {
        recent
            .into_iter()
            .rev()
            .map(|(_, role, text)| format!("{role}: {text}"))
            .collect::<Vec<_>>()
            .join("\n\n")
    };

    let eval_prompt = [
        "You evaluate whether a completed Synara heartbeat automation should stop.",
        "Return a JSON object with keys: stopMatched, confidence, reason.",
        "Respond with only the JSON object, no prose and no code fences.",
        "",
        "Decision rules:",
        "- stopMatched=true only if the completed run clearly satisfies the stop condition.",
        "- If the evidence is missing, indirect, ambiguous, or only says work continues, set stopMatched=false.",
        "- confidence must be a number from 0 to 1.",
        "- reason must be one concise sentence grounded in the run output.",
        "- Do not infer from the automation prompt alone; use the completed run output as evidence.",
        "",
        &format!("Automation: {}", run.name),
        "",
        "Saved automation prompt:",
        &limit_section(&run.prompt, 4_000),
        "",
        "Stop condition:",
        &limit_section(stop_when, 2_000),
        "",
        "Run user message:",
        &limit_section(&user_msg, 4_000),
        "",
        "Run assistant output:",
        &limit_section(&assistant_text, 12_000),
        "",
        "Recent thread context:",
        &limit_section(&context, 6_000),
    ]
    .join("\n");

    let schema = json!({
        "type": "object",
        "properties": {
            "stopMatched": {"type": "boolean"},
            "confidence": {"type": "number"},
            "reason": {"type": "string"},
        },
        "required": ["stopMatched", "confidence", "reason"],
    });

    let textgen_input = resolve_completion_text_generation_input(
        model_selection,
        run.provider_options.as_ref(),
        settings,
    );
    let attempt = evaluate(&textgen_input, &eval_prompt, &schema);
    let (stop_matched, confidence, reason) = match attempt {
        CompletionEvaluationAttempt::Evaluated(value) => (
            value
                .get("stopMatched")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            clamp_confidence(
                value
                    .get("confidence")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
            ),
            normalize_reason(value.get("reason").and_then(Value::as_str).unwrap_or("")),
        ),
        CompletionEvaluationAttempt::TimedOut => {
            let reason = normalize_reason("Stop check timed out.");
            let timed_out = failed_evaluation(&reason);
            let still_current = completion_policy_still_current(
                conn,
                &run.automation_id,
                &run.original_updated_at,
                &run.policy,
            );
            if still_current {
                let _ = record_completion_evaluation(
                    conn,
                    &run.run_id,
                    &timed_out,
                    false,
                    Some(&reason),
                    Some("warning"),
                    now,
                );
            } else {
                let _ = record_completion_evaluation(
                    conn,
                    &run.run_id,
                    &stale_evaluation(&timed_out),
                    false,
                    None,
                    None,
                    now,
                );
            }
            return CompletionEvaluationDisposition::Evaluated;
        }
        CompletionEvaluationAttempt::Failed(message) => {
            if completion_evaluation_provider_disabled_reason(model_selection, settings).is_some() {
                return CompletionEvaluationDisposition::Deferred;
            }
            let reason = normalize_reason(&format!("Stop check failed: {}", message));
            let evaluation = failed_evaluation(&reason);
            let _ = record_completion_evaluation(
                conn,
                &run.run_id,
                &evaluation,
                false,
                Some(&reason),
                Some("warning"),
                now,
            );
            return CompletionEvaluationDisposition::Evaluated;
        }
    };
    let raw_evaluation = json!({
        "stopMatched": stop_matched,
        "confidence": confidence,
        "reason": reason,
    });

    let policy_still_current = completion_policy_still_current(
        conn,
        &run.automation_id,
        &run.original_updated_at,
        &run.policy,
    );
    let evaluation = if policy_still_current {
        raw_evaluation.clone()
    } else {
        stale_evaluation(&raw_evaluation)
    };
    let matched = policy_still_current && stop_matched && confidence >= threshold;
    if !matched {
        let _ = record_completion_evaluation(
            conn,
            &run.run_id,
            &evaluation,
            false,
            None,
            None,
            now,
        );
        return CompletionEvaluationDisposition::Evaluated;
    }
    let changed = conn
        .execute(
            "UPDATE automation_definitions \
             SET enabled = 0, next_run_at = NULL, disabled_reason = 'completion', \
                 disabled_at = ?2, updated_at = ?2 \
             WHERE automation_id = ?1 AND enabled = 1 AND archived_at IS NULL \
               AND updated_at = ?3",
            params![run.automation_id, now, run.original_updated_at],
        )
        .unwrap_or(0);
    if changed != 1 {
        let stale = stale_evaluation(&raw_evaluation);
        let _ = record_completion_evaluation(
            conn,
            &run.run_id,
            &stale,
            false,
            None,
            None,
            now,
        );
        return CompletionEvaluationDisposition::Evaluated;
    }
    crate::automation::publish_definition_upserted_for_id(conn, &run.automation_id);
    let _ = record_completion_evaluation(
        conn,
        &run.run_id,
        &evaluation,
        true,
        None,
        None,
        now,
    );
    eprintln!(
        "automation {} completed its stop condition: {}",
        run.automation_id,
        evaluation
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
    );
    CompletionEvaluationDisposition::Evaluated
}

fn limit_section(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max {
        trimmed.to_string()
    } else {
        trimmed.chars().take(max).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_test_schema(conn: &rusqlite::Connection) {
        conn.execute_batch(
            "CREATE TABLE automation_definitions (
                automation_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, source_thread_id TEXT,
                name TEXT NOT NULL, prompt TEXT NOT NULL, schedule_json TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1, next_run_at TEXT,
                model_selection_json TEXT, provider_options_json TEXT,
                runtime_mode TEXT NOT NULL DEFAULT 'approval-required',
                interaction_mode TEXT NOT NULL DEFAULT 'default',
                worktree_mode TEXT NOT NULL DEFAULT 'local',
                mode TEXT NOT NULL DEFAULT 'standalone', target_thread_id TEXT,
                proposal_state TEXT, heartbeat_cooldown_seconds INTEGER NOT NULL DEFAULT 60,
                notification_policy TEXT, max_iterations INTEGER,
                stop_after_consecutive_failures INTEGER,
                consecutive_failure_count INTEGER NOT NULL DEFAULT 0,
                disabled_reason TEXT, disabled_at TEXT,
                completion_policy_json TEXT NOT NULL DEFAULT '{\"type\":\"none\"}',
                completion_policy_version INTEGER NOT NULL DEFAULT 0,
                completion_policy_updated_at TEXT,
                minimum_interval_seconds INTEGER NOT NULL DEFAULT 60,
                max_runtime_seconds INTEGER,
                retry_policy_json TEXT NOT NULL DEFAULT '{\"type\":\"none\"}',
                misfire_policy TEXT NOT NULL DEFAULT 'coalesce',
                acknowledged_risks_json TEXT NOT NULL DEFAULT '[]',
                iteration_count INTEGER NOT NULL DEFAULT 0,
                managed_by_project INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL, archived_at TEXT
            );
            CREATE TABLE automation_runs (
                run_id TEXT PRIMARY KEY, automation_id TEXT NOT NULL, project_id TEXT NOT NULL,
                thread_id TEXT, turn_id TEXT, trigger_type TEXT NOT NULL, status TEXT NOT NULL,
                scheduled_for TEXT NOT NULL, deferred_until TEXT, claimed_by TEXT, claimed_at TEXT,
                lease_expires_at TEXT, started_at TEXT, finished_at TEXT,
                thread_create_command_id TEXT, turn_start_command_id TEXT, message_id TEXT,
                error TEXT, result_json TEXT, permission_snapshot_json TEXT NOT NULL,
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL
            );
            CREATE TABLE projection_threads (
                thread_id TEXT PRIMARY KEY, deleted_at TEXT,
                pending_approval_count INTEGER NOT NULL DEFAULT 0,
                pending_user_input_count INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE projection_thread_sessions (
                thread_id TEXT PRIMARY KEY, status TEXT NOT NULL, active_turn_id TEXT
            );
            CREATE TABLE projection_turns (
                row_id INTEGER PRIMARY KEY AUTOINCREMENT, thread_id TEXT NOT NULL, turn_id TEXT,
                pending_message_id TEXT, assistant_message_id TEXT, state TEXT NOT NULL,
                requested_at TEXT NOT NULL, started_at TEXT, completed_at TEXT
            );
            CREATE TABLE projection_thread_messages (
                message_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, turn_id TEXT,
                role TEXT NOT NULL, text TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL
            );
            CREATE TABLE automation_pending_completion_evaluations (
                run_id TEXT PRIMARY KEY, automation_id TEXT, thread_id TEXT, finished_at TEXT
            );
            CREATE TABLE automation_settings (
                setting_key TEXT PRIMARY KEY, setting_value TEXT NOT NULL, updated_at TEXT NOT NULL
            );
            CREATE TABLE automation_scheduler_leases (
                lease_key TEXT PRIMARY KEY, owner_id TEXT NOT NULL, acquired_at TEXT NOT NULL,
                heartbeat_at TEXT NOT NULL, lease_expires_at TEXT NOT NULL
            );
            CREATE UNIQUE INDEX idx_automation_runs_unique_occurrence
                ON automation_runs (automation_id, scheduled_for)
                WHERE trigger_type = 'scheduled';
            CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY, kind TEXT NOT NULL DEFAULT 'project',
                title TEXT NOT NULL DEFAULT '', workspace_root TEXT NOT NULL,
                default_model_selection_json TEXT, scripts_json TEXT NOT NULL DEFAULT '[]',
                is_pinned INTEGER NOT NULL DEFAULT 0, space_id TEXT,
                additional_folders_json TEXT, deleted_at TEXT,
                created_at TEXT NOT NULL DEFAULT '2026-01-01T00:00:00.000Z',
                updated_at TEXT NOT NULL DEFAULT '2026-01-01T00:00:00.000Z'
            );",
        )
        .unwrap();
    }

    fn test_conn() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        init_test_schema(&conn);
        conn
    }

    fn test_state_file(tag: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "synara-automation-dispatch-{}-{tag}-{}.sqlite",
            std::process::id(),
            crate::orchestration_engine::uuid_v4()
        ));
        let _ = std::fs::remove_file(&path);
        let conn = rusqlite::Connection::open(&path).unwrap();
        init_test_schema(&conn);
        path
    }

    fn insert_project(
        conn: &rusqlite::Connection,
        project_id: &str,
        workspace_root: &str,
        scripts: &Value,
    ) {
        conn.execute(
            "INSERT INTO projection_projects \
             (project_id, kind, title, workspace_root, scripts_json) \
             VALUES (?1, 'project', 'Project', ?2, ?3)",
            params![project_id, workspace_root, scripts.to_string()],
        )
        .unwrap();
    }

    fn insert_definition(conn: &rusqlite::Connection, id: &str, mode: &str, target: Option<&str>) {
        conn.execute(
            "INSERT INTO automation_definitions \
             (automation_id, project_id, name, prompt, schedule_json, enabled, next_run_at, \
              model_selection_json, runtime_mode, interaction_mode, worktree_mode, mode, \
              target_thread_id, heartbeat_cooldown_seconds, minimum_interval_seconds, \
              stop_after_consecutive_failures, acknowledged_risks_json, created_at, updated_at) \
             VALUES (?1, 'project-1', 'Test automation', 'check status', \
                     '{\"type\":\"interval\",\"everySeconds\":3600}', 1, NULL, \
                     '{\"provider\":\"codex\",\"instanceId\":\"codex\",\"model\":\"gpt-5-codex\"}', \
                     'approval-required', 'default', 'local', ?2, ?3, 60, 60, 3, '[]', \
                     '2026-06-16T09:00:00.000Z', '2026-06-16T09:00:00.000Z')",
            params![id, mode, target],
        )
        .unwrap();
    }

    fn insert_deferred_run(
        conn: &rusqlite::Connection,
        run_id: &str,
        automation_id: &str,
        status: &str,
        scheduled_for: &str,
        deferred_until: Option<&str>,
        now: &str,
    ) {
        conn.execute(
            "INSERT INTO automation_runs \
             (run_id, automation_id, project_id, trigger_type, status, scheduled_for, \
              deferred_until, permission_snapshot_json, created_at, updated_at) \
             VALUES (?1, ?2, 'project-1', 'manual', ?3, ?4, ?5, '{}', ?6, ?6)",
            params![run_id, automation_id, status, scheduled_for, deferred_until, now],
        )
        .unwrap();
    }

    fn set_definition_due(conn: &rusqlite::Connection, automation_id: &str, due_at: &str) {
        conn.execute(
            "UPDATE automation_definitions SET next_run_at = ?2 WHERE automation_id = ?1",
            params![automation_id, due_at],
        )
        .unwrap();
    }

    fn seed_install_salt(conn: &rusqlite::Connection, salt: &str) {
        conn.execute(
            "INSERT INTO automation_settings (setting_key, setting_value, updated_at) \
             VALUES ('schedule-jitter-salt', ?1, '2026-06-16T09:00:00.000Z')",
            params![salt],
        )
        .unwrap();
    }

    fn provider_disabled_settings() -> Value {
        json!({
            "providers": {
                "codex": {"enabled": false},
                "claudeAgent": {"enabled": false},
                "cursor": {"enabled": false},
                "opencode": {"enabled": false},
                "droid": {"enabled": false}
            },
            "providerInstances": {
                "codex": {"driver": "codex", "enabled": false},
                "claudeAgent": {"driver": "claudeAgent", "enabled": false},
                "cursor": {"driver": "cursor", "enabled": false},
                "opencode": {"driver": "opencode", "enabled": false},
                "droid": {"driver": "droid", "enabled": false}
            },
            "textGenerationModelSelection": {"provider": "codex", "model": "gpt-5-codex"}
        })
    }

    fn provider_enabled_settings() -> Value {
        json!({
            "providers": {"codex": {"enabled": true}},
            "providerInstances": {
                "codex": {"driver": "codex", "enabled": true}
            },
            "textGenerationModelSelection": {"provider": "codex", "model": "gpt-5-codex"}
        })
    }

    #[test]
    fn scheduler_lease_is_exclusive_refreshes_and_reclaims_after_expiry() {
        let conn = test_conn();
        let t0 = "2026-06-16T10:00:00.000Z";
        assert!(try_acquire_scheduler_lease(&conn, "server-1", t0).unwrap());
        let (owner, expires): (String, String) = conn
            .query_row(
                "SELECT owner_id, lease_expires_at FROM automation_scheduler_leases \
                 WHERE lease_key = 'automation-scheduler'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(owner, "server-1");
        assert_eq!(expires, "2026-06-16T10:02:00.000Z");

        assert!(!try_acquire_scheduler_lease(
            &conn,
            "server-2",
            "2026-06-16T10:00:30.000Z"
        )
        .unwrap());

        // Same owner refreshes the lease.
        assert!(try_acquire_scheduler_lease(
            &conn,
            "server-1",
            "2026-06-16T10:00:30.000Z"
        )
        .unwrap());
        let expires: String = conn
            .query_row(
                "SELECT lease_expires_at FROM automation_scheduler_leases \
                 WHERE lease_key = 'automation-scheduler'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(expires, "2026-06-16T10:02:30.000Z");

        // Another owner is blocked until the refreshed lease expires, then reclaims.
        assert!(!try_acquire_scheduler_lease(
            &conn,
            "server-2",
            "2026-06-16T10:02:29.000Z"
        )
        .unwrap());
        assert!(try_acquire_scheduler_lease(
            &conn,
            "server-2",
            "2026-06-16T10:02:30.000Z"
        )
        .unwrap());
        let owner: String = conn
            .query_row(
                "SELECT owner_id FROM automation_scheduler_leases WHERE lease_key = 'automation-scheduler'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(owner, "server-2");
    }

    #[test]
    fn scheduler_pass_is_gated_by_lease_until_the_holder_runs() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-gate", "standalone", None);
        set_definition_due(&conn, "auto-gate", "2026-06-16T09:30:00.000Z");
        assert!(try_acquire_scheduler_lease(&conn, "holder", now).unwrap());

        let mut dispatched = Vec::new();
        let ran = run_due_once_on(&conn, now, "other", 3, &mut |job| {
            dispatched.push(job.automation.id.clone());
            Ok(())
        })
        .unwrap();
        assert!(!ran);
        assert!(dispatched.is_empty());
        let (iterations, next_run): (i64, Option<String>) = conn
            .query_row(
                "SELECT iteration_count, next_run_at FROM automation_definitions \
                 WHERE automation_id = 'auto-gate'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(iterations, 0);
        assert_eq!(next_run.as_deref(), Some("2026-06-16T09:30:00.000Z"));

        let ran = run_due_once_on(&conn, now, "holder", 3, &mut |job| {
            dispatched.push(job.automation.id.clone());
            Ok(())
        })
        .unwrap();
        assert!(ran);
        assert_eq!(dispatched, vec!["auto-gate".to_string()]);
        let (iterations, next_run): (i64, Option<String>) = conn
            .query_row(
                "SELECT iteration_count, next_run_at FROM automation_definitions \
                 WHERE automation_id = 'auto-gate'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(iterations, 1);
        assert_ne!(next_run.as_deref(), Some("2026-06-16T09:30:00.000Z"));
    }

    #[test]
    fn scheduler_pass_runs_deferred_first_with_shared_limit_and_due_ordering() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-deferred", "standalone", None);
        insert_deferred_run(
            &conn,
            "run-deferred",
            "auto-deferred",
            "pending",
            "2026-06-16T09:50:00.000Z",
            Some("2026-06-16T09:59:59.000Z"),
            "2026-06-16T09:50:00.000Z",
        );
        insert_definition(&conn, "auto-proposal", "standalone", None);
        set_definition_due(&conn, "auto-proposal", "2026-06-16T07:00:00.000Z");
        conn.execute(
            "UPDATE automation_definitions SET proposal_state = 'pending' \
             WHERE automation_id = 'auto-proposal'",
            [],
        )
        .unwrap();
        insert_definition(&conn, "auto-hb", "heartbeat", Some("hb-target"));
        set_definition_due(&conn, "auto-hb", "2026-06-16T08:00:00.000Z");
        insert_deferred_run(
            &conn,
            "run-hb-deferred",
            "auto-hb",
            "pending",
            "2026-06-16T08:00:00.000Z",
            Some("2026-06-16T12:00:00.000Z"),
            "2026-06-16T08:00:00.000Z",
        );
        insert_definition(&conn, "auto-b", "standalone", None);
        insert_definition(&conn, "auto-a", "standalone", None);
        insert_definition(&conn, "auto-c", "standalone", None);
        set_definition_due(&conn, "auto-b", "2026-06-16T09:00:00.000Z");
        set_definition_due(&conn, "auto-a", "2026-06-16T09:00:00.000Z");
        set_definition_due(&conn, "auto-c", "2026-06-16T08:30:00.000Z");

        let mut dispatched = Vec::new();
        let ran = run_due_once_on(&conn, now, "owner-1", 3, &mut |job| {
            dispatched.push((job.automation.id.clone(), job.run_id.clone()));
            Ok(())
        })
        .unwrap();
        assert!(ran);
        assert_eq!(dispatched.len(), 3);
        assert_eq!(dispatched[0], ("auto-deferred".to_string(), "run-deferred".to_string()));
        assert_eq!(dispatched[1].0, "auto-c");
        assert_eq!(dispatched[2].0, "auto-a");

        let (deferred_until, thread_id): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT deferred_until, thread_id FROM automation_runs WHERE run_id = 'run-deferred'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(deferred_until, None);
        assert_eq!(thread_id.as_deref(), Some("run-deferred-thread"));

        let (auto_b_iters, auto_b_next, auto_b_runs): (i64, Option<String>, i64) = conn
            .query_row(
                "SELECT d.iteration_count, d.next_run_at, \
                        (SELECT COUNT(*) FROM automation_runs r \
                         WHERE r.automation_id = d.automation_id AND r.trigger_type = 'scheduled') \
                 FROM automation_definitions d WHERE d.automation_id = 'auto-b'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(auto_b_iters, 0);
        assert_eq!(auto_b_next.as_deref(), Some("2026-06-16T09:00:00.000Z"));
        assert_eq!(auto_b_runs, 0);

        let (proposal_iters, proposal_runs): (i64, i64) = conn
            .query_row(
                "SELECT d.iteration_count, \
                        (SELECT COUNT(*) FROM automation_runs r \
                         WHERE r.automation_id = d.automation_id) \
                 FROM automation_definitions d WHERE d.automation_id = 'auto-proposal'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(proposal_iters, 0);
        assert_eq!(proposal_runs, 0);

        let hb_scheduled_runs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_runs \
                 WHERE automation_id = 'auto-hb' AND trigger_type = 'scheduled'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(hb_scheduled_runs, 0);
    }

    #[test]
    fn provider_disabled_scheduled_recurring_skips_without_consuming_iteration_and_resumes() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-provider-disabled", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET schedule_json = '{\"type\":\"interval\",\"everySeconds\":300}', \
                 max_iterations = 1, stop_after_consecutive_failures = 1 \
             WHERE automation_id = 'auto-provider-disabled'",
            [],
        )
        .unwrap();
        set_definition_due(&conn, "auto-provider-disabled", now);

        let disabled_settings = provider_disabled_settings();
        let mut dispatched = Vec::new();
        let ran = run_due_once_with_settings(
            &conn,
            now,
            "owner",
            3,
            &disabled_settings,
            &mut |job| {
                dispatched.push(job.run_id.clone());
                Ok(())
            },
        )
        .unwrap();
        assert!(ran);
        assert!(dispatched.is_empty());

        let (enabled, iterations, failures, next_run, disabled_reason): (
            i64,
            i64,
            i64,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT enabled, iteration_count, consecutive_failure_count, next_run_at, \
                        disabled_reason FROM automation_definitions \
                 WHERE automation_id = 'auto-provider-disabled'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(enabled, 1);
        assert_eq!(iterations, 0);
        assert_eq!(failures, 0);
        assert_eq!(next_run.as_deref(), Some("2026-06-16T10:05:00.000Z"));
        assert_eq!(disabled_reason, None);

        let (status, error, finished_at, result_json, deferred_until, thread_id, scheduled_for, trigger_type): (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
            String,
        ) = conn
            .query_row(
                "SELECT status, error, finished_at, result_json, deferred_until, thread_id, \
                        scheduled_for, trigger_type FROM automation_runs \
                 WHERE automation_id = 'auto-provider-disabled'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(status, "skipped");
        assert_eq!(
            error.as_deref(),
            Some("Codex is disabled in Settings > Providers.")
        );
        assert_eq!(finished_at.as_deref(), Some(now));
        assert_eq!(deferred_until, None);
        assert_eq!(thread_id, None);
        assert_eq!(scheduled_for, now);
        assert_eq!(trigger_type, "scheduled");
        let result: Value = serde_json::from_str(&result_json.unwrap()).unwrap();
        assert_eq!(result["outcome"], json!("no-findings"));
        assert_eq!(
            result["summary"],
            json!("Codex is disabled in Settings > Providers.")
        );
        assert_eq!(result["severity"], json!("info"));
        assert_eq!(result["unread"], json!(false));
        assert_eq!(result["archivedAt"], json!(now));

        let enabled_settings = provider_enabled_settings();
        let mut resumed = Vec::new();
        let ran = run_due_once_with_settings(
            &conn,
            "2026-06-16T10:05:00.000Z",
            "owner",
            3,
            &enabled_settings,
            &mut |job| {
                resumed.push((job.automation.id.clone(), job.run_id.clone()));
                Ok(())
            },
        )
        .unwrap();
        assert!(ran);
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].0, "auto-provider-disabled");
        let (iterations, next_run): (i64, Option<String>) = conn
            .query_row(
                "SELECT iteration_count, next_run_at FROM automation_definitions \
                 WHERE automation_id = 'auto-provider-disabled'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(iterations, 1);
        assert_eq!(next_run.as_deref(), Some("2026-06-16T10:10:00.000Z"));
        let scheduled_runs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_runs \
                 WHERE automation_id = 'auto-provider-disabled' \
                   AND trigger_type = 'scheduled'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(scheduled_runs, 2);
        let resumed_status: String = conn
            .query_row(
                "SELECT status FROM automation_runs WHERE run_id = ?1",
                params![resumed[0].1],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(resumed_status, "pending");
    }

    #[test]
    fn provider_disabled_scheduled_once_defers_until_provider_is_re_enabled() {
        let conn = test_conn();
        let run_at = "2026-06-16T10:00:15.000Z";
        let deferred_until = "2026-06-16T10:00:30.000Z";
        insert_definition(&conn, "auto-provider-disabled-once", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions SET schedule_json = ?1 \
             WHERE automation_id = 'auto-provider-disabled-once'",
            params![json!({"type": "once", "runAt": run_at}).to_string()],
        )
        .unwrap();
        set_definition_due(&conn, "auto-provider-disabled-once", run_at);

        let disabled_settings = provider_disabled_settings();
        let mut dispatched = Vec::new();
        let ran = run_due_once_with_settings(
            &conn,
            run_at,
            "owner",
            3,
            &disabled_settings,
            &mut |job| {
                dispatched.push(job.run_id.clone());
                Ok(())
            },
        )
        .unwrap();
        assert!(ran);
        assert!(dispatched.is_empty());

        let (run_id, status, deferred, thread_id): (
            String,
            String,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT run_id, status, deferred_until, thread_id FROM automation_runs \
                 WHERE automation_id = 'auto-provider-disabled-once'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(status, "pending");
        assert_eq!(deferred.as_deref(), Some(deferred_until));
        let planned_thread_id = format!("{run_id}-thread");
        assert_eq!(thread_id.as_deref(), Some(planned_thread_id.as_str()));
        let (enabled, iterations, next_run, disabled_reason): (
            i64,
            i64,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT enabled, iteration_count, next_run_at, disabled_reason \
                 FROM automation_definitions WHERE automation_id = 'auto-provider-disabled-once'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(enabled, 1);
        assert_eq!(iterations, 1);
        assert_eq!(next_run, None);
        assert_eq!(disabled_reason, None);

        let enabled_settings = provider_enabled_settings();
        let mut resumed = Vec::new();
        let ran = run_due_once_with_settings(
            &conn,
            deferred_until,
            "owner",
            3,
            &enabled_settings,
            &mut |job| {
                resumed.push((job.run_id.clone(), job.automation.id.clone()));
                Ok(())
            },
        )
        .unwrap();
        assert!(ran);
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].0, run_id);
        assert_eq!(resumed[0].1, "auto-provider-disabled-once");
        let (enabled, disabled_reason, next_run): (i64, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT enabled, disabled_reason, next_run_at FROM automation_definitions \
                 WHERE automation_id = 'auto-provider-disabled-once'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(enabled, 0);
        assert_eq!(disabled_reason.as_deref(), Some("schedule"));
        assert_eq!(next_run, None);
        let (status, deferred_until_after): (String, Option<String>) = conn
            .query_row(
                "SELECT status, deferred_until FROM automation_runs WHERE run_id = ?1",
                params![run_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "pending");
        assert_eq!(deferred_until_after, None);
        let scheduled_runs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_runs \
                 WHERE automation_id = 'auto-provider-disabled-once' \
                   AND trigger_type = 'scheduled'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(scheduled_runs, 1);
    }

    #[test]
    fn misfire_policy_skip_records_and_advances_missed_occurrence() {
        let conn = test_conn();
        let now = "2026-06-16T10:11:00.000Z";
        insert_definition(&conn, "auto-misfire-skip", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET schedule_json = '{\"type\":\"interval\",\"everySeconds\":300}', \
                 misfire_policy = 'skip', next_run_at = '2026-06-16T10:05:00.000Z' \
             WHERE automation_id = 'auto-misfire-skip'",
            [],
        )
        .unwrap();

        let settings = provider_enabled_settings();
        let mut dispatched = Vec::new();
        let ran = run_due_once_with_settings(&conn, now, "owner", 3, &settings, &mut |job| {
            dispatched.push(job.run_id.clone());
            Ok(())
        })
        .unwrap();
        assert!(ran);
        assert!(dispatched.is_empty());

        let (next_run, iterations, enabled): (Option<String>, i64, i64) = conn
            .query_row(
                "SELECT next_run_at, iteration_count, enabled FROM automation_definitions \
                 WHERE automation_id = 'auto-misfire-skip'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(next_run.as_deref(), Some("2026-06-16T10:15:00.000Z"));
        assert_eq!(iterations, 0);
        assert_eq!(enabled, 1);

        let (status, error, scheduled_for, trigger_type, thread_id, finished_at, result_json): (
            String,
            Option<String>,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT status, error, scheduled_for, trigger_type, thread_id, finished_at, \
                        result_json FROM automation_runs WHERE automation_id = 'auto-misfire-skip'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(status, "skipped");
        assert_eq!(error.as_deref(), Some("Scheduled occurrence was missed."));
        assert_eq!(scheduled_for, "2026-06-16T10:05:00.000Z");
        assert_eq!(trigger_type, "scheduled");
        assert_eq!(thread_id, None);
        assert_eq!(finished_at.as_deref(), Some(now));
        let result: Value = serde_json::from_str(&result_json.unwrap()).unwrap();
        assert_eq!(result["outcome"], json!("no-findings"));
        assert_eq!(
            result["summary"],
            json!("Scheduled occurrence was missed.")
        );
        assert_eq!(result["severity"], json!("info"));
        assert_eq!(result["unread"], json!(false));
        assert_eq!(result["archivedAt"], json!(now));

        let runs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_runs \
                 WHERE automation_id = 'auto-misfire-skip'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(runs, 1);
    }

    #[test]
    fn misfire_policy_run_latest_runs_current_slot_and_advances() {
        let conn = test_conn();
        let now = "2026-06-16T10:11:00.000Z";
        insert_definition(&conn, "auto-misfire-latest", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET schedule_json = '{\"type\":\"interval\",\"everySeconds\":300}', \
                 misfire_policy = 'run-latest', next_run_at = '2026-06-16T10:05:00.000Z' \
             WHERE automation_id = 'auto-misfire-latest'",
            [],
        )
        .unwrap();

        let settings = provider_enabled_settings();
        let mut dispatched = Vec::new();
        let ran = run_due_once_with_settings(&conn, now, "owner", 3, &settings, &mut |job| {
            dispatched.push((job.automation.id.clone(), job.scheduled_for.clone()));
            Ok(())
        })
        .unwrap();
        assert!(ran);
        assert_eq!(dispatched, vec![("auto-misfire-latest".to_string(), now.to_string())]);

        let (next_run, iterations): (Option<String>, i64) = conn
            .query_row(
                "SELECT next_run_at, iteration_count FROM automation_definitions \
                 WHERE automation_id = 'auto-misfire-latest'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(next_run.as_deref(), Some("2026-06-16T10:16:00.000Z"));
        assert_eq!(iterations, 1);

        let (status, scheduled_for, trigger_type): (String, String, String) = conn
            .query_row(
                "SELECT status, scheduled_for, trigger_type FROM automation_runs \
                 WHERE automation_id = 'auto-misfire-latest'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(status, "pending");
        assert_eq!(scheduled_for, now);
        assert_eq!(trigger_type, "scheduled");
    }

    #[test]
    fn duplicate_scheduled_occurrence_advances_schedule_without_dispatch_or_recount() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-crash-replay", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET schedule_json = '{\"type\":\"interval\",\"everySeconds\":300}', next_run_at = ?1 \
             WHERE automation_id = 'auto-crash-replay'",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO automation_runs \
             (run_id, automation_id, project_id, thread_id, turn_id, trigger_type, status, \
              scheduled_for, permission_snapshot_json, created_at, updated_at) \
             VALUES ('run-crashed', 'auto-crash-replay', 'project-1', NULL, NULL, 'scheduled', \
                     'interrupted', ?1, '{}', ?1, ?1)",
            params![now],
        )
        .unwrap();

        let settings = provider_enabled_settings();
        let mut dispatched = Vec::new();
        let ran = run_due_once_with_settings(&conn, now, "owner", 3, &settings, &mut |job| {
            dispatched.push(job.run_id.clone());
            Ok(())
        })
        .unwrap();
        assert!(ran);
        assert!(dispatched.is_empty());

        let (next_run, iterations, enabled): (Option<String>, i64, i64) = conn
            .query_row(
                "SELECT next_run_at, iteration_count, enabled FROM automation_definitions \
                 WHERE automation_id = 'auto-crash-replay'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(next_run.as_deref(), Some("2026-06-16T10:05:00.000Z"));
        assert_eq!(iterations, 0);
        assert_eq!(enabled, 1);

        let (runs, status): (i64, String) = conn
            .query_row(
                "SELECT COUNT(*), COALESCE(MAX(status), '') FROM automation_runs \
                 WHERE automation_id = 'auto-crash-replay'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(runs, 1);
        assert_eq!(status, "interrupted");
    }

    #[test]
    fn mark_run_started_claims_pending_run_and_rejects_cancelled_run() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-start", "standalone", None);
        insert_deferred_run(
            &conn,
            "run-start",
            "auto-start",
            "pending",
            now,
            Some("2026-06-16T10:00:10.000Z"),
            now,
        );
        mark_run_started(
            &conn,
            "run-start",
            "run-start-thread",
            "run-start-message",
            Some("run-start-thread-create"),
            "run-start-turn",
            now,
        )
        .unwrap();
        let (status, thread_id, started_at, message_id, create_id, turn_id, deferred_until): (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT status, thread_id, started_at, message_id, thread_create_command_id, \
                        turn_start_command_id, deferred_until \
                 FROM automation_runs WHERE run_id = 'run-start'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(status, "running");
        assert_eq!(thread_id.as_deref(), Some("run-start-thread"));
        assert_eq!(started_at.as_deref(), Some(now));
        assert_eq!(message_id.as_deref(), Some("run-start-message"));
        assert_eq!(create_id.as_deref(), Some("run-start-thread-create"));
        assert_eq!(turn_id.as_deref(), Some("run-start-turn"));
        assert_eq!(deferred_until, None);

        conn.execute(
            "UPDATE automation_runs SET status = 'cancelled' WHERE run_id = 'run-start'",
            [],
        )
        .unwrap();
        let error = require_run_still_dispatching(
            &conn,
            "run-start",
            "Automation run was cancelled before starting the automation turn.",
        )
        .unwrap_err();
        assert_eq!(
            error.0,
            "Automation run was cancelled before starting the automation turn."
        );

        insert_deferred_run(
            &conn,
            "run-cancelled",
            "auto-start",
            "cancelled",
            now,
            None,
            now,
        );
        let error = mark_run_started(
            &conn,
            "run-cancelled",
            "run-cancelled-thread",
            "run-cancelled-message",
            Some("run-cancelled-create"),
            "run-cancelled-turn",
            now,
        )
        .unwrap_err();
        assert_eq!(error.0, "Automation run was cancelled before dispatch started.");
        let (status, started_at): (String, Option<String>) = conn
            .query_row(
                "SELECT status, started_at FROM automation_runs WHERE run_id = 'run-cancelled'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "cancelled");
        assert_eq!(started_at, None);
    }

    #[test]
    fn dispatch_failure_accounts_consecutive_failures_and_auto_disables() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-fail", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET stop_after_consecutive_failures = 2, next_run_at = '2026-06-16T09:00:00.000Z' \
             WHERE automation_id = 'auto-fail'",
            [],
        )
        .unwrap();
        insert_deferred_run(
            &conn,
            "run-fail-1",
            "auto-fail",
            "pending",
            now,
            None,
            now,
        );
        mark_run_dispatch_failed(&conn, "run-fail-1", "automation turn start: boom", now)
            .unwrap();
        let (status, error, finished_at, result_json): (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT status, error, finished_at, result_json \
                 FROM automation_runs WHERE run_id = 'run-fail-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(status, "failed");
        assert_eq!(error.as_deref(), Some("automation turn start: boom"));
        assert_eq!(finished_at.as_deref(), Some(now));
        let result: Value = serde_json::from_str(&result_json.unwrap()).unwrap();
        assert_eq!(result["outcome"], json!("needs-attention"));
        assert_eq!(result["summary"], json!("automation turn start: boom"));
        assert_eq!(result["severity"], json!("error"));
        assert_eq!(result["unread"], json!(true));
        assert_eq!(result["archivedAt"], Value::Null);
        let (failures, enabled, disabled_reason, next_run): (
            i64,
            i64,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT consecutive_failure_count, enabled, disabled_reason, next_run_at \
                 FROM automation_definitions WHERE automation_id = 'auto-fail'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(failures, 1);
        assert_eq!(enabled, 1);
        assert_eq!(disabled_reason, None);
        assert_eq!(next_run.as_deref(), Some("2026-06-16T09:00:00.000Z"));

        insert_deferred_run(
            &conn,
            "run-fail-2",
            "auto-fail",
            "pending",
            now,
            None,
            now,
        );
        mark_run_dispatch_failed(&conn, "run-fail-2", "second boom", now).unwrap();
        let (failures, enabled, disabled_reason, disabled_at, next_run_at): (
            i64,
            i64,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT consecutive_failure_count, enabled, disabled_reason, disabled_at, \
                        next_run_at FROM automation_definitions WHERE automation_id = 'auto-fail'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(failures, 2);
        assert_eq!(enabled, 0);
        assert_eq!(disabled_reason.as_deref(), Some("failures"));
        assert_eq!(disabled_at.as_deref(), Some(now));
        assert_eq!(next_run_at, None);
        let second_result: Value = conn
            .query_row(
                "SELECT result_json FROM automation_runs WHERE run_id = 'run-fail-2'",
                [],
                |row| {
                    let raw: Option<String> = row.get(0)?;
                    Ok(serde_json::from_str(&raw.unwrap()).unwrap())
                },
            )
            .unwrap();
        assert_eq!(
            second_result["summary"],
            json!("second boom\n\nAutomation was stopped after 2 consecutive failed runs.")
        );

        insert_deferred_run(
            &conn,
            "run-fail-3",
            "auto-fail",
            "pending",
            now,
            None,
            now,
        );
        conn.execute(
            "UPDATE automation_runs SET status = 'succeeded' WHERE run_id = 'run-fail-3'",
            [],
        )
        .unwrap();
        mark_run_dispatch_failed(&conn, "run-fail-3", "late", now).unwrap();
        let (status, error): (String, Option<String>) = conn
            .query_row(
                "SELECT status, error FROM automation_runs WHERE run_id = 'run-fail-3'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "succeeded");
        assert_eq!(error, None);
    }

    #[test]
    fn dispatch_failure_stops_at_max_iterations_and_truncates_notice() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-max", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET stop_after_consecutive_failures = 3, max_iterations = 1, iteration_count = 1, \
                 next_run_at = '2026-06-16T09:00:00.000Z' \
             WHERE automation_id = 'auto-max'",
            [],
        )
        .unwrap();
        insert_deferred_run(
            &conn,
            "run-max",
            "auto-max",
            "pending",
            now,
            None,
            now,
        );
        mark_run_dispatch_failed(&conn, "run-max", "boom", now).unwrap();
        let (enabled, disabled_reason, failures): (i64, Option<String>, i64) = conn
            .query_row(
                "SELECT enabled, disabled_reason, consecutive_failure_count \
                 FROM automation_definitions WHERE automation_id = 'auto-max'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(enabled, 0);
        assert_eq!(disabled_reason.as_deref(), Some("max-iterations"));
        assert_eq!(failures, 1);
        let max_result: Value = conn
            .query_row(
                "SELECT result_json FROM automation_runs WHERE run_id = 'run-max'",
                [],
                |row| {
                    let raw: Option<String> = row.get(0)?;
                    Ok(serde_json::from_str(&raw.unwrap()).unwrap())
                },
            )
            .unwrap();
        assert_eq!(max_result["summary"], json!("boom"));

        insert_definition(&conn, "auto-long", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions SET stop_after_consecutive_failures = 1 \
             WHERE automation_id = 'auto-long'",
            [],
        )
        .unwrap();
        insert_deferred_run(
            &conn,
            "run-long",
            "auto-long",
            "pending",
            now,
            None,
            now,
        );
        let long_error = "x".repeat(3_000);
        mark_run_dispatch_failed(&conn, "run-long", &long_error, now).unwrap();
        let long_result: Value = conn
            .query_row(
                "SELECT result_json FROM automation_runs WHERE run_id = 'run-long'",
                [],
                |row| {
                    let raw: Option<String> = row.get(0)?;
                    Ok(serde_json::from_str(&raw.unwrap()).unwrap())
                },
            )
            .unwrap();
        let summary = long_result["summary"].as_str().unwrap();
        assert!(summary.chars().count() <= 2_000);
        assert!(summary.ends_with("Automation was stopped after 1 consecutive failed runs."));
    }

    #[test]
    fn module_compiles() {
        assert!(iso_now().len() > 10);
    }

    #[test]
    fn deferred_heartbeat_retries_then_skips_after_the_ten_minute_window() {
        let conn = test_conn();
        let scheduled_for = "2026-06-16T10:00:00.000Z";
        let now = "2026-06-16T10:02:00.000Z";
        insert_definition(&conn, "auto-hb", "heartbeat", Some("target-thread"));
        conn.execute(
            "INSERT INTO projection_threads (thread_id) VALUES ('target-thread')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_turns \
             (thread_id, turn_id, state, requested_at, started_at, completed_at) \
             VALUES ('target-thread', 'turn-running', 'running', ?1, ?1, NULL)",
            params![scheduled_for],
        )
        .unwrap();
        insert_deferred_run(
            &conn,
            "run-deferred",
            "auto-hb",
            "pending",
            scheduled_for,
            Some("2026-06-16T10:01:59.000Z"),
            scheduled_for,
        );

        assert!(prepare_deferred_retry(&conn, "run-deferred", now)
            .unwrap()
            .is_none());
        let (status, deferred_until): (String, Option<String>) = conn
            .query_row(
                "SELECT status, deferred_until FROM automation_runs WHERE run_id = 'run-deferred'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "pending");
        assert_eq!(
            deferred_until.as_deref(),
            Some("2026-06-16T10:02:15.000Z")
        );

        let expired = "2026-06-16T10:10:00.000Z";
        assert!(prepare_deferred_retry(&conn, "run-deferred", expired)
            .unwrap()
            .is_none());
        let (status, deferred_until, error, result_json): (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT status, deferred_until, error, result_json FROM automation_runs WHERE run_id = 'run-deferred'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(status, "skipped");
        assert_eq!(deferred_until, None);
        assert_eq!(error.as_deref(), Some("Target thread has an active turn."));
        let result: Value = serde_json::from_str(&result_json.unwrap()).unwrap();
        assert_eq!(result["outcome"], json!("no-findings"));
        assert_eq!(result["summary"], json!("Target thread has an active turn."));
        assert_eq!(result["severity"], json!("info"));
        assert_eq!(result["unread"], json!(false));
        assert_eq!(result["archivedAt"], json!(expired));
    }

    #[test]
    fn deferred_retry_leaves_paused_definitions_pending() {
        let conn = test_conn();
        let scheduled_for = "2026-06-16T10:00:00.000Z";
        let now = "2026-06-16T10:02:00.000Z";
        insert_definition(&conn, "auto-paused", "heartbeat", Some("target-thread"));
        conn.execute(
            "UPDATE automation_definitions SET enabled = 0, disabled_reason = 'user' \
             WHERE automation_id = 'auto-paused'",
            [],
        )
        .unwrap();
        insert_deferred_run(
            &conn,
            "run-paused",
            "auto-paused",
            "pending",
            scheduled_for,
            Some("2026-06-16T10:01:59.000Z"),
            scheduled_for,
        );
        assert!(prepare_deferred_retry(&conn, "run-paused", now)
            .unwrap()
            .is_none());
        let (status, deferred_until): (String, Option<String>) = conn
            .query_row(
                "SELECT status, deferred_until FROM automation_runs WHERE run_id = 'run-paused'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "pending");
        assert_eq!(
            deferred_until.as_deref(),
            Some("2026-06-16T10:01:59.000Z")
        );
    }

    #[test]
    fn pending_completion_without_thread_records_warning_and_preserves_triage() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-eval", "heartbeat", Some("target-thread"));
        conn.execute(
            "UPDATE automation_definitions \
             SET completion_policy_json = '{\"type\":\"ai-evaluated\",\"stopWhen\":\"done\",\"confidenceThreshold\":0.8}' \
             WHERE automation_id = 'auto-eval'",
            [],
        )
        .unwrap();
        let base_result = json!({
            "outcome": "findings",
            "summary": "Existing summary",
            "unread": false,
            "archivedAt": "2026-06-16T09:30:00.000Z",
        });
        conn.execute(
            "INSERT INTO automation_runs \
             (run_id, automation_id, project_id, thread_id, trigger_type, status, scheduled_for, \
              result_json, permission_snapshot_json, created_at, updated_at) \
             VALUES ('run-eval', 'auto-eval', 'project-1', NULL, 'manual', 'succeeded', ?1, ?2, '{}', ?1, ?1)",
            params![now, base_result.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO automation_pending_completion_evaluations \
             (run_id, automation_id, thread_id, finished_at) \
             VALUES ('run-eval', 'auto-eval', NULL, ?1)",
            params![now],
        )
        .unwrap();

        let processed =
            process_pending_completion_evaluations(&conn, now).unwrap();
        assert_eq!(processed, 1);
        let result_json: String = conn
            .query_row(
                "SELECT result_json FROM automation_runs WHERE run_id = 'run-eval'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let result: Value = serde_json::from_str(&result_json).unwrap();
        assert_eq!(result["outcome"], json!("findings"));
        assert_eq!(
            result["summary"],
            json!("Stop check skipped because the automation run has no target thread.")
        );
        assert_eq!(result["severity"], json!("warning"));
        assert_eq!(result["unread"], json!(false));
        assert_eq!(
            result["archivedAt"],
            json!("2026-06-16T09:30:00.000Z")
        );
        assert_eq!(
            result["completionEvaluation"]["reason"],
            json!("Stop check skipped because the automation run has no target thread.")
        );
        assert_eq!(result["completionEvaluation"]["stopMatched"], json!(false));
    }

    fn insert_completed_run_for_completion(
        conn: &rusqlite::Connection,
        run_id: &str,
        automation_id: &str,
        thread_id: Option<&str>,
        now: &str,
    ) {
        conn.execute(
            "INSERT INTO automation_runs \
             (run_id, automation_id, project_id, thread_id, trigger_type, status, scheduled_for, \
              message_id, finished_at, permission_snapshot_json, created_at, updated_at) \
             VALUES (?1, ?2, 'project-1', ?3, 'manual', 'succeeded', ?4, ?5, ?4, '{}', ?4, ?4)",
            params![
                run_id,
                automation_id,
                thread_id,
                now,
                format!("{run_id}-message")
            ],
        )
        .unwrap();
    }

    fn set_completion_policy(conn: &rusqlite::Connection, automation_id: &str) {
        conn.execute(
            "UPDATE automation_definitions \
             SET completion_policy_json = '{\"type\":\"ai-evaluated\",\"stopWhen\":\"done\",\"confidenceThreshold\":0.8}' \
             WHERE automation_id = ?1",
            params![automation_id],
        )
        .unwrap();
    }

    fn run_result(conn: &rusqlite::Connection, run_id: &str) -> Option<Value> {
        conn.query_row(
            "SELECT result_json FROM automation_runs WHERE run_id = ?1",
            params![run_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .unwrap()
        .and_then(|raw| serde_json::from_str(&raw).ok())
    }

    #[test]
    fn completion_textgen_resolution_matches_upstream_provider_instance_routing() {
        let codex_work_settings = json!({
            "providers": {"codex": {"enabled": true}, "cursor": {"enabled": true}},
            "providerInstances": {
                "codex_work": {
                    "driver": "codex",
                    "displayName": "Codex Work",
                    "config": {"homePath": "/tmp/codex-work-home", "accountId": "work"}
                }
            },
            "textGenerationModelSelection": {"provider": "cursor", "instanceId": "cursor", "model": "composer-2"}
        });
        let codex_work_selection = json!({
            "provider": "codex",
            "instanceId": "codex_work",
            "model": "gpt-5-codex"
        });
        let stale_options = json!({
            "codex": {"homePath": "/tmp/stale-codex-home", "environment": {"STALE_CODEX_ENV": "must-not-leak"}},
            "claudeAgent": {"homePath": "/tmp/stale-claude-home"}
        });
        let input = resolve_completion_text_generation_input(
            Some(&codex_work_selection),
            Some(&stale_options),
            &codex_work_settings,
        );
        assert_eq!(input.model_selection, Some(codex_work_selection.clone()));
        assert_eq!(
            input.provider_options,
            Some(json!({"codex": {"homePath": "/tmp/codex-work-home", "accountId": "work"}}))
        );
        assert_eq!(input.codex_home_path.as_deref(), Some("/tmp/codex-work-home"));
        assert_eq!(completion_evaluation_payload(&input), json!({}));

        let claude_settings = json!({
            "providers": {"claudeAgent": {"enabled": true}},
            "providerInstances": {
                "claude_work": {
                    "driver": "claudeAgent",
                    "config": {
                        "homePath": "/tmp/claude-work-home",
                        "configDir": "/tmp/claude-work-cfg",
                        "binaryPath": "claude-work"
                    }
                }
            }
        });
        let claude_selection = json!({
            "provider": "claudeAgent",
            "instanceId": "claude_work",
            "model": "claude-opus-5-5"
        });
        let claude_input =
            resolve_completion_text_generation_input(Some(&claude_selection), None, &claude_settings);
        assert_eq!(claude_input.model_selection, Some(claude_selection.clone()));
        assert_eq!(
            claude_input.provider_options,
            Some(json!({
                "claudeAgent": {
                    "environment": {"CLAUDE_CONFIG_DIR": "/tmp/claude-work-cfg"},
                    "binaryPath": "claude-work",
                    "homePath": "/tmp/claude-work-home"
                }
            }))
        );
        let claude_payload = completion_evaluation_payload(&claude_input);
        assert_eq!(claude_payload["textGenerationModelSelection"], claude_selection);
        assert_eq!(
            claude_payload["providerOptions"],
            claude_input.provider_options.clone().unwrap()
        );

        let fallback_settings = json!({
            "providers": {"cursor": {"enabled": true}, "antigravity": {"enabled": true}},
            "textGenerationModelSelection": {"provider": "cursor", "model": "composer-2"}
        });
        let antigravity_selection =
            json!({"provider": "antigravity", "model": "Gemini 3.5 Flash"});
        let fallback_input = resolve_completion_text_generation_input(
            Some(&antigravity_selection),
            None,
            &fallback_settings,
        );
        assert_eq!(
            fallback_input.model_selection,
            Some(json!({"provider": "cursor", "instanceId": "cursor", "model": "composer-2"}))
        );
        assert_eq!(fallback_input.provider_options, None);
        assert_eq!(
            completion_evaluation_provider_disabled_reason(
                Some(&antigravity_selection),
                &fallback_settings
            ),
            None
        );

        let removed_settings = json!({
            "providers": {"cursor": {"enabled": true}},
            "providerInstances": {},
            "textGenerationModelSelection": {"provider": "cursor", "instanceId": "cursor", "model": "composer-2"}
        });
        let removed_selection = json!({
            "provider": "codex",
            "instanceId": "codex_removed",
            "model": "gpt-5-codex"
        });
        let removed_input = resolve_completion_text_generation_input(
            Some(&removed_selection),
            Some(&stale_options),
            &removed_settings,
        );
        assert_eq!(
            removed_input.model_selection,
            Some(json!({"provider": "cursor", "instanceId": "cursor", "model": "composer-2"}))
        );
        assert_eq!(removed_input.provider_options, None);

        let disabled_settings = json!({
            "providers": {"cursor": {"enabled": true}},
            "providerInstances": {
                "codex_disabled_completion": {
                    "driver": "codex",
                    "displayName": "Codex Disabled Completion",
                    "enabled": false,
                    "config": {"homePath": "/tmp/disabled-home", "accountId": "disabled"}
                }
            },
            "textGenerationModelSelection": {"provider": "cursor", "instanceId": "cursor", "model": "composer-2"}
        });
        let disabled_selection = json!({
            "provider": "codex",
            "instanceId": "codex_disabled_completion",
            "model": "gpt-5-codex"
        });
        let disabled_input = resolve_completion_text_generation_input(
            Some(&disabled_selection),
            Some(&stale_options),
            &disabled_settings,
        );
        assert_eq!(
            disabled_input.model_selection,
            Some(json!({"provider": "cursor", "instanceId": "cursor", "model": "composer-2"}))
        );
        assert_eq!(disabled_input.provider_options, None);

        let missing_fallback_settings = json!({
            "providers": {"codex": {"enabled": true}},
            "textGenerationModelSelection": {
                "provider": "codex",
                "instanceId": "codex_fallback_removed",
                "model": "gpt-5-codex"
            }
        });
        let gemini_selection = json!({
            "provider": "antigravity",
            "instanceId": "gemini",
            "model": "gemini-2.5-pro"
        });
        assert_eq!(
            completion_evaluation_provider_disabled_reason(
                Some(&gemini_selection),
                &missing_fallback_settings
            ),
            Some("Provider instance 'codex_fallback_removed' is not configured.".to_string())
        );
        assert_eq!(
            resolve_completion_text_generation_input(
                Some(&gemini_selection),
                Some(&stale_options),
                &missing_fallback_settings
            ),
            CompletionTextGenerationInput::default()
        );

        let disabled_all_settings = json!({
            "providers": {"codex": {"enabled": false}},
            "providerInstances": {"codex": {"driver": "codex", "enabled": false}},
            "textGenerationModelSelection": {"provider": "codex", "model": "gpt-5.6-luna"}
        });
        assert_eq!(
            completion_evaluation_provider_disabled_reason(
                Some(&antigravity_selection),
                &disabled_all_settings
            ),
            Some("Codex is disabled in Settings > Providers.".to_string())
        );
    }

    #[test]
    fn completion_timeout_records_warning_without_disabling_and_does_not_retry() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-eval", "heartbeat", Some("target-thread"));
        set_completion_policy(&conn, "auto-eval");
        conn.execute(
            "INSERT INTO projection_threads (thread_id) VALUES ('target-thread')",
            [],
        )
        .unwrap();
        insert_completed_run_for_completion(
            &conn,
            "run-timeout",
            "auto-eval",
            Some("target-thread"),
            now,
        );
        let settings = json!({
            "providers": {"codex": {"enabled": true}},
            "textGenerationModelSelection": {"provider": "codex", "model": "gpt-5-codex"}
        });
        let mut calls = 0;
        let processed = process_pending_completion_evaluations_with(
            &conn,
            now,
            &settings,
            &mut |_input, _prompt, _schema| {
                calls += 1;
                CompletionEvaluationAttempt::TimedOut
            },
        )
        .unwrap();
        assert_eq!(processed, 1);
        assert_eq!(calls, 1);
        let result = run_result(&conn, "run-timeout").unwrap();
        assert_eq!(result["completionEvaluation"]["stopMatched"], json!(false));
        assert_eq!(result["completionEvaluation"]["confidence"], json!(0.0));
        assert_eq!(
            result["completionEvaluation"]["reason"],
            json!("Stop check timed out.")
        );
        assert_eq!(result["summary"], json!("Stop check timed out."));
        assert_eq!(result["severity"], json!("warning"));
        let enabled: i64 = conn
            .query_row(
                "SELECT enabled FROM automation_definitions WHERE automation_id = 'auto-eval'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(enabled, 1);

        let again = process_pending_completion_evaluations_with(
            &conn,
            now,
            &settings,
            &mut |_input, _prompt, _schema| {
                calls += 1;
                CompletionEvaluationAttempt::TimedOut
            },
        )
        .unwrap();
        assert_eq!(again, 0);
        assert_eq!(calls, 1);
    }

    #[test]
    fn stale_timed_out_stop_check_records_stale_reason_not_timeout_warning() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-eval", "heartbeat", Some("target-thread"));
        set_completion_policy(&conn, "auto-eval");
        conn.execute(
            "INSERT INTO projection_threads (thread_id) VALUES ('target-thread')",
            [],
        )
        .unwrap();
        insert_completed_run_for_completion(
            &conn,
            "run-stale-timeout",
            "auto-eval",
            Some("target-thread"),
            now,
        );
        let settings = json!({
            "providers": {"codex": {"enabled": true}},
            "textGenerationModelSelection": {"provider": "codex", "model": "gpt-5-codex"}
        });
        let processed = process_pending_completion_evaluations_with(
            &conn,
            now,
            &settings,
            &mut |_input, _prompt, _schema| {
                conn.execute(
                    "UPDATE automation_definitions \
                     SET name = 'Retitled heartbeat monitor', updated_at = '2026-06-16T10:00:05.000Z' \
                     WHERE automation_id = 'auto-eval'",
                    [],
                )
                .unwrap();
                CompletionEvaluationAttempt::TimedOut
            },
        )
        .unwrap();
        assert_eq!(processed, 1);
        let result = run_result(&conn, "run-stale-timeout").unwrap();
        let stale_reason =
            "Stop check ignored because the automation changed before evaluation finished.";
        assert_eq!(result["completionEvaluation"]["stopMatched"], json!(false));
        assert_eq!(result["completionEvaluation"]["reason"], json!(stale_reason));
        assert_eq!(result["summary"], json!(stale_reason));
        assert!(
            !result["summary"]
                .as_str()
                .unwrap()
                .to_lowercase()
                .contains("timed out")
        );
        let enabled: i64 = conn
            .query_row(
                "SELECT enabled FROM automation_definitions WHERE automation_id = 'auto-eval'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(enabled, 1);
    }

    #[test]
    fn provider_disabled_stop_evaluation_defers_then_resumes() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-eval", "heartbeat", Some("target-thread"));
        set_completion_policy(&conn, "auto-eval");
        conn.execute(
            "UPDATE automation_definitions SET model_selection_json = \
             '{\"provider\":\"antigravity\",\"model\":\"Gemini 3.5 Flash\"}' \
             WHERE automation_id = 'auto-eval'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_threads (thread_id) VALUES ('target-thread')",
            [],
        )
        .unwrap();
        insert_completed_run_for_completion(
            &conn,
            "run-deferred-eval",
            "auto-eval",
            Some("target-thread"),
            now,
        );

        let disabled_settings = json!({
            "providers": {
                "codex": {"enabled": false},
                "claudeAgent": {"enabled": false},
                "cursor": {"enabled": false},
                "opencode": {"enabled": false},
                "droid": {"enabled": false}
            },
            "providerInstances": {
                "codex": {"driver": "codex", "enabled": false},
                "claudeAgent": {"driver": "claudeAgent", "enabled": false},
                "cursor": {"driver": "cursor", "enabled": false},
                "opencode": {"driver": "opencode", "enabled": false},
                "droid": {"driver": "droid", "enabled": false}
            },
            "textGenerationModelSelection": {"provider": "codex", "model": "gpt-5.6-luna"}
        });
        let mut calls = 0;
        let deferred = process_pending_completion_evaluations_with(
            &conn,
            now,
            &disabled_settings,
            &mut |_input, _prompt, _schema| {
                calls += 1;
                CompletionEvaluationAttempt::Evaluated(
                    json!({"stopMatched": true, "confidence": 0.95, "reason": "done"}),
                )
            },
        )
        .unwrap();
        assert_eq!(deferred, 0);
        assert_eq!(calls, 0);
        assert_eq!(run_result(&conn, "run-deferred-eval"), None);
        let enabled: i64 = conn
            .query_row(
                "SELECT enabled FROM automation_definitions WHERE automation_id = 'auto-eval'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(enabled, 1);

        let enabled_settings = json!({
            "providers": {
                "codex": {"enabled": true},
                "claudeAgent": {"enabled": false},
                "cursor": {"enabled": false},
                "opencode": {"enabled": false},
                "droid": {"enabled": false},
                "antigravity": {"enabled": true}
            },
            "providerInstances": {
                "codex": {"driver": "codex", "enabled": true},
                "claudeAgent": {"driver": "claudeAgent", "enabled": false},
                "cursor": {"driver": "cursor", "enabled": false},
                "opencode": {"driver": "opencode", "enabled": false},
                "droid": {"driver": "droid", "enabled": false}
            },
            "textGenerationModelSelection": {"provider": "codex", "model": "gpt-5.6-luna"}
        });
        let mut seen: Option<CompletionTextGenerationInput> = None;
        let resumed = process_pending_completion_evaluations_with(
            &conn,
            now,
            &enabled_settings,
            &mut |input, _prompt, _schema| {
                seen = Some(input.clone());
                CompletionEvaluationAttempt::Evaluated(
                    json!({"stopMatched": true, "confidence": 0.95, "reason": "the PR is ready"}),
                )
            },
        )
        .unwrap();
        assert_eq!(resumed, 1);
        let seen = seen.unwrap();
        assert_eq!(
            seen.model_selection,
            Some(json!({"provider": "codex", "instanceId": "codex", "model": "gpt-5.6-luna"}))
        );
        assert_eq!(seen.provider_options, None);
        let result = run_result(&conn, "run-deferred-eval").unwrap();
        assert_eq!(result["completionEvaluation"]["stopMatched"], json!(true));
        assert_eq!(
            result["summary"],
            json!("Stopped: the PR is ready")
        );
        let (enabled, disabled_reason): (i64, Option<String>) = conn
            .query_row(
                "SELECT enabled, disabled_reason FROM automation_definitions WHERE automation_id = 'auto-eval'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(enabled, 0);
        assert_eq!(disabled_reason.as_deref(), Some("completion"));
    }

    #[test]
    fn standalone_stop_evaluation_is_discovered_and_disables_at_match() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-standalone", "standalone", None);
        set_completion_policy(&conn, "auto-standalone");
        conn.execute(
            "INSERT INTO projection_threads (thread_id) VALUES ('standalone-thread')",
            [],
        )
        .unwrap();
        insert_completed_run_for_completion(
            &conn,
            "run-standalone",
            "auto-standalone",
            Some("standalone-thread"),
            now,
        );
        let settings = json!({
            "providers": {"codex": {"enabled": true}},
            "textGenerationModelSelection": {"provider": "codex", "model": "gpt-5-codex"}
        });
        let processed = process_pending_completion_evaluations_with(
            &conn,
            now,
            &settings,
            &mut |_input, _prompt, _schema| {
                CompletionEvaluationAttempt::Evaluated(
                    json!({"stopMatched": true, "confidence": 0.9, "reason": "goal met"}),
                )
            },
        )
        .unwrap();
        assert_eq!(processed, 1);
        let result = run_result(&conn, "run-standalone").unwrap();
        assert_eq!(result["completionEvaluation"]["stopMatched"], json!(true));
        assert_eq!(result["outcome"], json!("no-findings"));
        let (enabled, disabled_reason): (i64, Option<String>) = conn
            .query_row(
                "SELECT enabled, disabled_reason FROM automation_definitions WHERE automation_id = 'auto-standalone'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(enabled, 0);
        assert_eq!(disabled_reason.as_deref(), Some("completion"));
    }

    fn pending_completion_run(run_id: &str, automation_id: &str) -> PendingCompletionRun {
        PendingCompletionRun {
            run_id: run_id.to_string(),
            automation_id: automation_id.to_string(),
            thread_id: Some("target-thread".to_string()),
            turn_id: None,
            message_id: Some(format!("{run_id}-message")),
            name: "Test automation".to_string(),
            prompt: "check status".to_string(),
            policy: json!({
                "type": "ai-evaluated",
                "stopWhen": "done",
                "confidenceThreshold": 0.8
            }),
            original_updated_at: "2026-06-16T09:00:00.000Z".to_string(),
            model_selection: Some(json!({
                "provider": "codex",
                "instanceId": "codex",
                "model": "gpt-5-codex"
            })),
            provider_options: None,
        }
    }

    #[test]
    fn completion_queue_tracks_queued_and_inflight_runs_with_capacity_backpressure() {
        let queue = CompletionEvaluationQueue::new(2);
        assert_eq!(
            queue.admit(pending_completion_run("run-1", "auto-1")),
            CompletionEvaluationEnqueueOutcome::Queued
        );
        assert!(queue.is_queued("run-1"));
        assert_eq!(
            queue.admit(pending_completion_run("run-1", "auto-1")),
            CompletionEvaluationEnqueueOutcome::Duplicate
        );
        assert_eq!(queue.queued_count(), 1);

        assert_eq!(
            queue.admit(pending_completion_run("run-2", "auto-1")),
            CompletionEvaluationEnqueueOutcome::Queued
        );
        assert_eq!(
            queue.admit(pending_completion_run("run-3", "auto-2")),
            CompletionEvaluationEnqueueOutcome::Full {
                automation_id: "auto-2".to_string(),
                run_id: "run-3".to_string(),
            }
        );
        assert!(!queue.is_queued("run-3"));
        assert_eq!(queue.queued_count(), 2);

        let first = queue.take_ready().unwrap();
        assert_eq!(first.run_id, "run-1");
        assert!(queue.is_queued("run-1"));
        assert_eq!(
            queue.admit(pending_completion_run("run-3", "auto-2")),
            CompletionEvaluationEnqueueOutcome::Full {
                automation_id: "auto-2".to_string(),
                run_id: "run-3".to_string(),
            }
        );

        queue.finish("run-1");
        assert!(!queue.is_queued("run-1"));
        assert_eq!(queue.queued_count(), 1);
        assert_eq!(
            queue.admit(pending_completion_run("run-3", "auto-2")),
            CompletionEvaluationEnqueueOutcome::Queued
        );
        assert_eq!(queue.take_ready().unwrap().run_id, "run-2");
        assert_eq!(queue.take_ready().unwrap().run_id, "run-3");

        // A finished/interrupted run is eligible for rediscovery admission again.
        queue.finish("run-2");
        assert_eq!(
            queue.admit(pending_completion_run("run-2", "auto-1")),
            CompletionEvaluationEnqueueOutcome::Queued
        );
    }

    #[tokio::test]
    async fn two_completion_workers_drain_queue_with_at_most_two_active_jobs() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let queue = Arc::new(CompletionEvaluationQueue::new(8));
        for index in 0..6 {
            assert_eq!(
                queue.admit(pending_completion_run(&format!("run-{index}"), "auto-1")),
                CompletionEvaluationEnqueueOutcome::Queued
            );
        }
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let mut handles = Vec::new();
        for _ in 0..AUTOMATION_COMPLETION_EVALUATION_WORKERS {
            let queue = Arc::clone(&queue);
            let active = Arc::clone(&active);
            let max_active = Arc::clone(&max_active);
            let tx = tx.clone();
            handles.push(tokio::spawn(async move {
                loop {
                    let run = queue.take().await;
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    max_active.fetch_max(current, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    queue.finish(&run.run_id);
                    let _ = tx.send(run.run_id);
                }
            }));
        }
        drop(tx);
        let mut completed = Vec::new();
        for _ in 0..6 {
            match tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await {
                Ok(Some(run_id)) => completed.push(run_id),
                other => panic!("timed out draining completion queue: {other:?}"),
            }
        }
        for handle in handles {
            handle.abort();
        }
        assert_eq!(completed.len(), 6);
        assert_eq!(queue.queued_count(), 0);
        assert!(
            max_active.load(Ordering::SeqCst) <= AUTOMATION_COMPLETION_EVALUATION_WORKERS
        );
        assert!(max_active.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn completion_backlog_enqueue_respects_capacity_and_rediscovers_after_slot_frees() {
        let conn = test_conn();
        insert_definition(&conn, "auto-queue", "heartbeat", Some("target-thread"));
        set_completion_policy(&conn, "auto-queue");
        for (index, run_id) in ["run-1", "run-2", "run-3"].iter().enumerate() {
            let finished_at = format!("2026-06-16T10:0{}:00.000Z", index + 1);
            insert_completed_run_for_completion(
                &conn,
                run_id,
                "auto-queue",
                Some("target-thread"),
                &finished_at,
            );
        }
        let settings = json!({
            "providers": {"codex": {"enabled": true}},
            "textGenerationModelSelection": {"provider": "codex", "model": "gpt-5-codex"}
        });
        let queue = CompletionEvaluationQueue::new(2);
        enqueue_pending_completion_evaluations_with(&conn, &queue, &settings).unwrap();
        assert_eq!(queue.queued_count(), 2);
        assert!(queue.is_queued("run-1"));
        assert!(queue.is_queued("run-2"));
        assert!(!queue.is_queued("run-3"));

        let first = queue.take_ready().unwrap();
        let second = queue.take_ready().unwrap();
        assert_eq!(
            (first.run_id.as_str(), second.run_id.as_str()),
            ("run-1", "run-2")
        );
        enqueue_pending_completion_evaluations_with(&conn, &queue, &settings).unwrap();
        assert!(!queue.is_queued("run-3"));
        assert_eq!(queue.queued_count(), 2);

        conn.execute(
            "UPDATE automation_runs SET result_json = ?2 WHERE run_id = ?1",
            params![
                "run-1",
                json!({
                    "outcome": "unknown",
                    "summary": null,
                    "unread": true,
                    "archivedAt": null,
                    "completionEvaluation": {
                        "stopMatched": false,
                        "confidence": 0.0,
                        "reason": "Stop condition was not met."
                    }
                })
                .to_string()
            ],
        )
        .unwrap();
        queue.finish("run-1");
        enqueue_pending_completion_evaluations_with(&conn, &queue, &settings).unwrap();
        assert!(!queue.is_queued("run-1"));
        assert!(queue.is_queued("run-3"));
        assert_eq!(queue.take_ready().unwrap().run_id, "run-3");
    }

    #[test]
    fn completion_backlog_enqueue_skips_provider_disabled_runs_until_recovered() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-provider", "heartbeat", Some("target-thread"));
        set_completion_policy(&conn, "auto-provider");
        insert_completed_run_for_completion(
            &conn,
            "run-provider",
            "auto-provider",
            Some("target-thread"),
            now,
        );
        let disabled_settings = json!({
            "providers": {
                "codex": {"enabled": false},
                "claudeAgent": {"enabled": false},
                "cursor": {"enabled": false},
                "opencode": {"enabled": false},
                "droid": {"enabled": false}
            },
            "providerInstances": {
                "codex": {"driver": "codex", "enabled": false},
                "claudeAgent": {"driver": "claudeAgent", "enabled": false},
                "cursor": {"driver": "cursor", "enabled": false},
                "opencode": {"driver": "opencode", "enabled": false},
                "droid": {"driver": "droid", "enabled": false}
            },
            "textGenerationModelSelection": {"provider": "codex", "model": "gpt-5.6-luna"}
        });
        let queue = CompletionEvaluationQueue::new(10);
        enqueue_pending_completion_evaluations_with(&conn, &queue, &disabled_settings).unwrap();
        assert_eq!(queue.queued_count(), 0);
        assert!(!queue.is_queued("run-provider"));
        assert_eq!(run_result(&conn, "run-provider"), None);

        let enabled_settings = json!({
            "providers": {"codex": {"enabled": true}},
            "providerInstances": {
                "codex": {"driver": "codex", "enabled": true}
            },
            "textGenerationModelSelection": {"provider": "codex", "model": "gpt-5-codex"}
        });
        enqueue_pending_completion_evaluations_with(&conn, &queue, &enabled_settings).unwrap();
        assert_eq!(queue.queued_count(), 1);
        assert!(queue.is_queued("run-provider"));
        assert_eq!(run_result(&conn, "run-provider"), None);
    }

    #[test]
    fn completion_job_evaluates_only_the_admitted_run_snapshot() {
        let conn = test_conn();
        insert_definition(&conn, "auto-job", "heartbeat", Some("target-thread"));
        set_completion_policy(&conn, "auto-job");
        conn.execute(
            "INSERT INTO projection_threads (thread_id) VALUES ('target-thread')",
            [],
        )
        .unwrap();
        insert_completed_run_for_completion(
            &conn,
            "run-job",
            "auto-job",
            Some("target-thread"),
            "2026-06-16T10:00:00.000Z",
        );
        insert_completed_run_for_completion(
            &conn,
            "other-job",
            "auto-job",
            Some("target-thread"),
            "2026-06-16T10:01:00.000Z",
        );
        let settings = json!({
            "providers": {"codex": {"enabled": true}},
            "textGenerationModelSelection": {"provider": "codex", "model": "gpt-5-codex"}
        });
        let pending = list_pending_completion_runs(&conn, 10).unwrap();
        let job = pending
            .iter()
            .find(|run| run.run_id == "run-job")
            .unwrap()
            .clone();
        let disposition = process_completion_evaluation_job_with(
            &conn,
            &job,
            "2026-06-16T10:02:00.000Z",
            &settings,
            &mut |_input, _prompt, _schema| {
                CompletionEvaluationAttempt::Evaluated(json!({
                    "stopMatched": true,
                    "confidence": 0.95,
                    "reason": "goal met"
                }))
            },
        );
        assert_eq!(
            disposition,
            Some(CompletionEvaluationDisposition::Evaluated)
        );
        let result = run_result(&conn, "run-job").unwrap();
        assert!(result["completionEvaluation"].is_object());
        assert_eq!(result["completionEvaluation"]["stopMatched"], json!(true));
        assert_eq!(run_result(&conn, "other-job"), None);
    }

    #[test]
    fn due_pass_advances_daily_schedule_with_deterministic_install_jitter() {
        let conn = test_conn();
        seed_install_salt(&conn, "install-salt");
        let now = "2026-06-17T09:30:15.000Z";
        insert_definition(&conn, "automation-a", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions SET schedule_json = ?1, next_run_at = ?2 \
             WHERE automation_id = 'automation-a'",
            params![
                json!({"type": "daily", "timeOfDay": "09:30"}).to_string(),
                now
            ],
        )
        .unwrap();
        let settings = provider_enabled_settings();
        let mut dispatched = Vec::new();
        let ran = run_due_once_with_settings(&conn, now, "owner", 3, &settings, &mut |job| {
            dispatched.push((job.automation.id.clone(), job.scheduled_for.clone()));
            Ok(())
        })
        .unwrap();
        assert!(ran);
        assert_eq!(
            dispatched,
            vec![("automation-a".to_string(), now.to_string())]
        );
        let next_run: Option<String> = conn
            .query_row(
                "SELECT next_run_at FROM automation_definitions \
                 WHERE automation_id = 'automation-a'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(next_run.as_deref(), Some("2026-06-18T09:30:15.000Z"));
    }

    #[test]
    fn due_pass_preserves_dense_cron_cadence_with_long_jitter() {
        let conn = test_conn();
        seed_install_salt(&conn, "install-salt");
        let now = "2026-06-16T10:00:33.000Z";
        insert_definition(&conn, "automation-0", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions SET schedule_json = ?1, next_run_at = ?2 \
             WHERE automation_id = 'automation-0'",
            params![
                json!({"type": "cron", "expression": "* * * * *", "timezone": "UTC"}).to_string(),
                now
            ],
        )
        .unwrap();
        let settings = provider_enabled_settings();
        let ran = run_due_once_with_settings(&conn, now, "owner", 3, &settings, &mut |_job| {
            Ok(())
        })
        .unwrap();
        assert!(ran);
        let next_run: Option<String> = conn
            .query_row(
                "SELECT next_run_at FROM automation_definitions \
                 WHERE automation_id = 'automation-0'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(next_run.as_deref(), Some("2026-06-16T10:01:33.000Z"));
    }

    #[test]
    fn due_pass_creates_one_stable_persisted_install_salt() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-salt", "standalone", None);
        set_definition_due(&conn, "auto-salt", now);
        let settings = provider_enabled_settings();
        let ran = run_due_once_with_settings(&conn, now, "owner", 3, &settings, &mut |_job| {
            Ok(())
        })
        .unwrap();
        assert!(ran);
        let first: String = conn
            .query_row(
                "SELECT setting_value FROM automation_settings \
                 WHERE setting_key = 'schedule-jitter-salt'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(first.len() > 20);
        let second =
            crate::automation::get_or_create_install_salt(&conn, "2026-06-16T10:05:00.000Z")
                .unwrap();
        assert_eq!(second, first);
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM automation_settings", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn scheduler_wake_filter_matches_upstream_event_shapes() {
        assert!(should_wake_scheduler(&json!({
            "type": "definition-upserted",
            "definition": {"id": "auto-1"}
        })));
        assert!(should_wake_scheduler(&json!({
            "type": "definition-deleted",
            "automationId": "auto-1"
        })));
        assert!(should_wake_scheduler(&json!({
            "type": "run-upserted",
            "run": {"deferredUntil": "2026-06-16T10:00:15.000Z"}
        })));
        assert!(should_wake_scheduler(&json!({
            "type": "run-upserted",
            "run": {
                "deferredUntil": null,
                "result": {"completionEvaluation": {"stopMatched": false}}
            }
        })));
        assert!(should_wake_scheduler(&json!({
            "type": "run-upserted",
            "run": {"result": {"completionEvaluation": null}}
        })));
        assert!(!should_wake_scheduler(&json!({
            "type": "run-upserted",
            "run": {"deferredUntil": null}
        })));
        assert!(!should_wake_scheduler(&json!({
            "type": "run-upserted",
            "run": {"result": {"outcome": "no-findings"}}
        })));
        assert!(!should_wake_scheduler(&json!({
            "type": "run-upserted",
            "run": {"result": null}
        })));
        assert!(!should_wake_scheduler(&json!({"type": "run-upserted"})));
        assert!(!should_wake_scheduler(&json!({
            "type": "snapshot",
            "definitions": []
        })));
        assert!(!should_wake_scheduler(&Value::Null));
        assert!(!should_wake_scheduler(&json!({"type": 7})));
    }

    #[test]
    fn scheduler_delay_matches_upstream_next_delay_semantics() {
        let now_ms = parse_iso_ms_opt("2026-06-16T10:00:00.000Z").unwrap();
        assert_eq!(scheduler_delay_ms(60_000, None, now_ms), 60_000);
        assert_eq!(
            scheduler_delay_ms(60_000, Some("not-a-date"), now_ms),
            60_000
        );
        assert_eq!(
            scheduler_delay_ms(60_000, Some("2026-06-16T10:00:45.000Z"), now_ms),
            45_000
        );
        assert_eq!(
            scheduler_delay_ms(60_000, Some("2026-06-16T10:05:00.000Z"), now_ms),
            60_000
        );
        assert_eq!(
            scheduler_delay_ms(60_000, Some("2026-06-16T09:59:00.000Z"), now_ms),
            1_000
        );
        assert_eq!(
            scheduler_delay_ms(60_000, Some("2026-06-16T10:00:00.000Z"), now_ms),
            1_000
        );
        assert_eq!(
            scheduler_delay_ms(60_000, Some("2026-06-16T10:00:00.500Z"), now_ms),
            1_000
        );
        // A test interval below the one-second floor still caps the delay.
        assert_eq!(
            scheduler_delay_ms(200, Some("2026-06-16T10:00:05.000Z"), now_ms),
            200
        );
        assert_eq!(
            scheduler_delay_ms(200, Some("2026-06-16T09:00:00.000Z"), now_ms),
            200
        );
        assert_eq!(scheduler_delay_ms(0, None, now_ms), 1);
    }

    #[test]
    fn earliest_next_run_at_matches_upstream_repository_selection() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-enabled", "standalone", None);
        set_definition_due(&conn, "auto-enabled", "2026-06-16T10:30:00.000Z");
        insert_definition(&conn, "auto-disabled", "standalone", None);
        set_definition_due(&conn, "auto-disabled", "2026-06-16T10:05:00.000Z");
        conn.execute(
            "UPDATE automation_definitions SET enabled = 0 WHERE automation_id = 'auto-disabled'",
            [],
        )
        .unwrap();
        insert_definition(&conn, "auto-archived", "standalone", None);
        set_definition_due(&conn, "auto-archived", "2026-06-16T10:06:00.000Z");
        conn.execute(
            "UPDATE automation_definitions SET archived_at = ?1 \
             WHERE automation_id = 'auto-archived'",
            params![now],
        )
        .unwrap();
        assert_eq!(
            earliest_next_run_at_on(&conn).unwrap().as_deref(),
            Some("2026-06-16T10:30:00.000Z")
        );

        // A heartbeat with a pending deferred run is owned by the deferred
        // scan; its retry later than the enabled definition does not win.
        insert_definition(&conn, "auto-heartbeat", "heartbeat", Some("hb-thread"));
        set_definition_due(&conn, "auto-heartbeat", "2026-06-16T10:10:00.000Z");
        insert_deferred_run(
            &conn,
            "run-hb-deferred",
            "auto-heartbeat",
            "pending",
            "2026-06-16T10:10:00.000Z",
            Some("2026-06-16T10:45:00.000Z"),
            now,
        );
        assert_eq!(
            earliest_next_run_at_on(&conn).unwrap().as_deref(),
            Some("2026-06-16T10:30:00.000Z")
        );

        // A pending deferred run contributes its retry time even when its own
        // definition still has a later next_run_at.
        insert_deferred_run(
            &conn,
            "run-enabled-deferred",
            "auto-enabled",
            "pending",
            now,
            Some("2026-06-16T10:20:00.000Z"),
            now,
        );
        assert_eq!(
            earliest_next_run_at_on(&conn).unwrap().as_deref(),
            Some("2026-06-16T10:20:00.000Z")
        );

        insert_deferred_run(
            &conn,
            "run-finished-deferred",
            "auto-enabled",
            "succeeded",
            now,
            Some("2026-06-16T10:02:00.000Z"),
            now,
        );
        insert_deferred_run(
            &conn,
            "run-pending-no-defer",
            "auto-enabled",
            "pending",
            now,
            None,
            now,
        );
        assert_eq!(
            earliest_next_run_at_on(&conn).unwrap().as_deref(),
            Some("2026-06-16T10:20:00.000Z")
        );

        // Once the heartbeat's deferred run is no longer pending, its earlier
        // definition time enters the candidates.
        conn.execute(
            "UPDATE automation_runs SET status = 'succeeded' WHERE run_id = 'run-hb-deferred'",
            [],
        )
        .unwrap();
        assert_eq!(
            earliest_next_run_at_on(&conn).unwrap().as_deref(),
            Some("2026-06-16T10:10:00.000Z")
        );

        conn.execute(
            "UPDATE automation_definitions SET enabled = 0 WHERE automation_id = 'auto-heartbeat'",
            [],
        )
        .unwrap();
        assert_eq!(
            earliest_next_run_at_on(&conn).unwrap().as_deref(),
            Some("2026-06-16T10:20:00.000Z")
        );
    }

    #[tokio::test]
    async fn scheduler_loop_wakes_long_sleep_and_collapses_duplicate_wakeups() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (wake_tx, wake_rx) = mpsc::channel::<()>(1);
        let (pass_tx, mut pass_rx) = mpsc::unbounded_channel::<()>();
        let passes = Arc::new(AtomicUsize::new(0));
        let passes_for_loop = Arc::clone(&passes);
        let loop_handle = tokio::spawn(run_scheduler_loop(
            wake_rx,
            move || {
                passes_for_loop.fetch_add(1, Ordering::SeqCst);
                let _ = pass_tx.send(());
            },
            || Duration::from_secs(3_600),
        ));
        let outcome = tokio::time::timeout(Duration::from_secs(5), async {
            pass_rx.recv().await.expect("first pass");
            assert_eq!(passes.load(Ordering::SeqCst), 1);

            // Duplicate wakeups while sleeping collapse into one pending wake.
            assert!(wake_tx.try_send(()).is_ok());
            assert!(matches!(
                wake_tx.try_send(()),
                Err(mpsc::error::TrySendError::Full(()))
            ));
            pass_rx.recv().await.expect("woken pass");
            assert_eq!(passes.load(Ordering::SeqCst), 2);
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(
                passes.load(Ordering::SeqCst),
                2,
                "duplicate wakeups must collapse to one wake"
            );

            wake_tx.try_send(()).unwrap();
            pass_rx.recv().await.expect("second woken pass");
            assert_eq!(passes.load(Ordering::SeqCst), 3);
        })
        .await;
        loop_handle.abort();
        outcome.expect("scheduler loop wake race timed out");
    }

    #[tokio::test]
    async fn scheduler_loop_wakes_on_upsert_and_delete_events() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (event_tx, event_rx) = broadcast::channel::<Value>(16);
        let (wake_tx, wake_rx) = mpsc::channel::<()>(1);
        let forwarder = tokio::spawn(forward_wakeups(event_rx, wake_tx));
        let (pass_tx, mut pass_rx) = mpsc::unbounded_channel::<()>();
        let passes = Arc::new(AtomicUsize::new(0));
        let passes_for_loop = Arc::clone(&passes);
        let loop_handle = tokio::spawn(run_scheduler_loop(
            wake_rx,
            move || {
                passes_for_loop.fetch_add(1, Ordering::SeqCst);
                let _ = pass_tx.send(());
            },
            || Duration::from_secs(3_600),
        ));
        let outcome = tokio::time::timeout(Duration::from_secs(5), async {
            pass_rx.recv().await.expect("first pass");
            assert_eq!(passes.load(Ordering::SeqCst), 1);

            event_tx
                .send(json!({"type": "snapshot", "definitions": []}))
                .unwrap();
            event_tx
                .send(json!({
                    "type": "run-upserted",
                    "run": {"deferredUntil": null}
                }))
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(
                passes.load(Ordering::SeqCst),
                1,
                "unrelated automation events must not wake the scheduler"
            );

            event_tx
                .send(json!({
                    "type": "definition-upserted",
                    "definition": {"id": "auto-1"}
                }))
                .unwrap();
            pass_rx.recv().await.expect("definition-upserted wake");
            assert_eq!(passes.load(Ordering::SeqCst), 2);

            tokio::time::sleep(Duration::from_millis(50)).await;
            event_tx
                .send(json!({
                    "type": "definition-deleted",
                    "automationId": "auto-1"
                }))
                .unwrap();
            pass_rx.recv().await.expect("definition-deleted wake");
            assert_eq!(passes.load(Ordering::SeqCst), 3);
        })
        .await;
        loop_handle.abort();
        forwarder.abort();
        outcome.expect("scheduler event wake timed out");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scheduler_loop_never_overlaps_passes() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let (wake_tx, wake_rx) = mpsc::channel::<()>(1);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let passes = Arc::new(AtomicUsize::new(0));
        let active_for_loop = Arc::clone(&active);
        let max_active_for_loop = Arc::clone(&max_active);
        let passes_for_loop = Arc::clone(&passes);
        let block_first = Arc::new(AtomicBool::new(true));
        let block_first_for_loop = Arc::clone(&block_first);
        let loop_handle = tokio::spawn(run_scheduler_loop(
            wake_rx,
            move || {
                let now_active = active_for_loop.fetch_add(1, Ordering::SeqCst) + 1;
                max_active_for_loop.fetch_max(now_active, Ordering::SeqCst);
                passes_for_loop.fetch_add(1, Ordering::SeqCst);
                let _ = entered_tx.send(());
                if block_first_for_loop.swap(false, Ordering::SeqCst) {
                    let _ = release_rx.recv_timeout(Duration::from_secs(5));
                }
                active_for_loop.fetch_sub(1, Ordering::SeqCst);
            },
            || Duration::from_secs(3_600),
        ));
        let outcome = tokio::time::timeout(Duration::from_secs(5), async {
            entered_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("first pass started");
            // Wakeups queued during an active pass collapse into one pending wake.
            assert!(wake_tx.try_send(()).is_ok());
            assert!(matches!(
                wake_tx.try_send(()),
                Err(mpsc::error::TrySendError::Full(()))
            ));
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(passes.load(Ordering::SeqCst), 1);
            assert_eq!(active.load(Ordering::SeqCst), 1);

            release_tx.send(()).unwrap();
            entered_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("queued wake runs one follow-up pass");
            assert_eq!(passes.load(Ordering::SeqCst), 2);
            assert_eq!(
                max_active.load(Ordering::SeqCst),
                1,
                "scheduler passes must never overlap"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(
                passes.load(Ordering::SeqCst),
                2,
                "queued duplicate wakeups must collapse to one follow-up pass"
            );
        })
        .await;
        loop_handle.abort();
        outcome.expect("scheduler loop non-overlap watch timed out");
    }

    fn drain_subscription(receiver: &mut broadcast::Receiver<Value>) -> Vec<Value> {
        let mut events = Vec::new();
        loop {
            match receiver.try_recv() {
                Ok(event) => events.push(event),
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(broadcast::error::TryRecvError::Empty) => break,
                Err(broadcast::error::TryRecvError::Closed) => break,
            }
        }
        events
    }

    fn run_upserted_for(events: &[Value], run_id: &str) -> Vec<Value> {
        events
            .iter()
            .filter(|event| {
                event["type"] == json!("run-upserted") && event["run"]["id"] == json!(run_id)
            })
            .cloned()
            .collect()
    }

    fn definition_upserted_for(events: &[Value], automation_id: &str) -> Vec<Value> {
        events
            .iter()
            .filter(|event| {
                event["type"] == json!("definition-upserted")
                    && event["definition"]["id"] == json!(automation_id)
            })
            .cloned()
            .collect()
    }

    fn set_run_snapshot_provider_options(
        conn: &rusqlite::Connection,
        run_id: &str,
        now: &str,
    ) {
        let snapshot = json!({
            "provider": "codex",
            "modelSelection": {
                "provider": "codex",
                "instanceId": "codex",
                "model": "gpt-5-codex"
            },
            "runtimeMode": "approval-required",
            "interactionMode": "default",
            "worktreeMode": "local",
            "allowedCapabilities": ["send-turn"],
            "createdAt": now,
            "providerOptions": {"codex": {"apiKey": "do-not-stream"}}
        });
        conn.execute(
            "UPDATE automation_runs SET permission_snapshot_json = ?2 WHERE run_id = ?1",
            params![run_id, snapshot.to_string()],
        )
        .unwrap();
    }

    #[test]
    fn deferred_retry_publishes_sanitized_run_upserted_for_defer_and_skip() {
        let conn = test_conn();
        let scheduled_for = "2026-06-16T10:00:00.000Z";
        let now = "2026-06-16T10:02:00.000Z";
        insert_definition(&conn, "auto-defer-publish", "heartbeat", Some("defer-publish-target"));
        conn.execute(
            "INSERT INTO projection_threads (thread_id) VALUES ('defer-publish-target')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_turns \
             (thread_id, turn_id, state, requested_at, started_at, completed_at) \
             VALUES ('defer-publish-target', 'turn-defer-publish', 'running', ?1, ?1, NULL)",
            params![scheduled_for],
        )
        .unwrap();
        insert_deferred_run(
            &conn,
            "run-defer-publish",
            "auto-defer-publish",
            "pending",
            scheduled_for,
            Some("2026-06-16T10:01:59.000Z"),
            scheduled_for,
        );
        set_run_snapshot_provider_options(&conn, "run-defer-publish", scheduled_for);

        let mut receiver = crate::automation::subscribe_events();
        assert!(prepare_deferred_retry(&conn, "run-defer-publish", now)
            .unwrap()
            .is_none());
        let events = drain_subscription(&mut receiver);
        let upserts = run_upserted_for(&events, "run-defer-publish");
        assert_eq!(upserts.len(), 1);
        let event = &upserts[0];
        assert_eq!(event["run"]["automationId"], json!("auto-defer-publish"));
        assert_eq!(event["run"]["projectId"], json!("project-1"));
        assert_eq!(event["run"]["status"], json!("pending"));
        assert_eq!(
            event["run"]["deferredUntil"],
            json!("2026-06-16T10:02:15.000Z")
        );
        assert!(
            event["run"]["permissionSnapshot"]
                .get("providerOptions")
                .is_none()
        );
        assert_eq!(
            event["run"]["permissionSnapshot"]["provider"],
            json!("codex")
        );
        assert!(should_wake_scheduler(event));

        let expired = "2026-06-16T10:10:00.000Z";
        assert!(prepare_deferred_retry(&conn, "run-defer-publish", expired)
            .unwrap()
            .is_none());
        let events = drain_subscription(&mut receiver);
        let upserts = run_upserted_for(&events, "run-defer-publish");
        assert_eq!(upserts.len(), 1);
        let event = &upserts[0];
        assert_eq!(event["run"]["status"], json!("skipped"));
        assert_eq!(event["run"]["deferredUntil"], Value::Null);
        assert_eq!(event["run"]["result"]["outcome"], json!("no-findings"));
        assert!(
            event["run"]["permissionSnapshot"]
                .get("providerOptions")
                .is_none()
        );
        assert!(!should_wake_scheduler(event));
    }

    #[test]
    fn deferred_retry_provider_disabled_publishes_deferred_run_and_paused_definitions_do_not() {
        let conn = test_conn();
        let scheduled_for = "2026-06-16T10:00:00.000Z";
        let now = "2026-06-16T10:02:00.000Z";
        insert_definition(&conn, "auto-provider-defer-pub", "heartbeat", Some("provider-defer-target"));
        insert_deferred_run(
            &conn,
            "run-provider-defer-pub",
            "auto-provider-defer-pub",
            "pending",
            scheduled_for,
            Some("2026-06-16T10:01:59.000Z"),
            scheduled_for,
        );
        let settings = provider_disabled_settings();
        let mut receiver = crate::automation::subscribe_events();
        assert!(
            prepare_deferred_retry_with_settings(&conn, "run-provider-defer-pub", now, &settings)
                .unwrap()
                .is_none()
        );
        let events = drain_subscription(&mut receiver);
        let upserts = run_upserted_for(&events, "run-provider-defer-pub");
        assert_eq!(upserts.len(), 1);
        assert_eq!(
            upserts[0]["run"]["deferredUntil"],
            json!(retry_after_now(now))
        );
        assert_eq!(upserts[0]["run"]["status"], json!("pending"));
        assert!(should_wake_scheduler(&upserts[0]));

        insert_definition(&conn, "auto-paused-defer-pub", "heartbeat", Some("paused-defer-target"));
        conn.execute(
            "UPDATE automation_definitions SET enabled = 0, disabled_reason = 'user' \
             WHERE automation_id = 'auto-paused-defer-pub'",
            [],
        )
        .unwrap();
        insert_deferred_run(
            &conn,
            "run-paused-defer-pub",
            "auto-paused-defer-pub",
            "pending",
            scheduled_for,
            Some("2026-06-16T10:01:59.000Z"),
            scheduled_for,
        );
        assert!(prepare_deferred_retry(&conn, "run-paused-defer-pub", now)
            .unwrap()
            .is_none());
        let events = drain_subscription(&mut receiver);
        assert!(run_upserted_for(&events, "run-paused-defer-pub").is_empty());
    }

    #[test]
    fn completion_evaluation_write_publishes_wake_relevant_run_upserted() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-eval-pub", "standalone", None);
        set_completion_policy(&conn, "auto-eval-pub");
        conn.execute(
            "UPDATE automation_definitions \
             SET provider_options_json = '{\"codex\":{\"apiKey\":\"do-not-stream\"}}' \
             WHERE automation_id = 'auto-eval-pub'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_threads (thread_id) VALUES ('eval-pub-thread')",
            [],
        )
        .unwrap();
        insert_completed_run_for_completion(
            &conn,
            "run-eval-pub",
            "auto-eval-pub",
            Some("eval-pub-thread"),
            now,
        );
        set_run_snapshot_provider_options(&conn, "run-eval-pub", now);
        let settings = json!({
            "providers": {"codex": {"enabled": true}},
            "textGenerationModelSelection": {"provider": "codex", "model": "gpt-5-codex"}
        });
        let mut receiver = crate::automation::subscribe_events();
        let processed = process_pending_completion_evaluations_with(
            &conn,
            now,
            &settings,
            &mut |_input, _prompt, _schema| {
                CompletionEvaluationAttempt::Evaluated(
                    json!({"stopMatched": true, "confidence": 0.9, "reason": "goal met"}),
                )
            },
        )
        .unwrap();
        assert_eq!(processed, 1);

        let events = drain_subscription(&mut receiver);
        let upserts = run_upserted_for(&events, "run-eval-pub");
        assert_eq!(upserts.len(), 1);
        let event = &upserts[0];
        assert_eq!(event["run"]["automationId"], json!("auto-eval-pub"));
        assert_eq!(event["run"]["projectId"], json!("project-1"));
        assert_eq!(event["run"]["status"], json!("succeeded"));
        assert_eq!(
            event["run"]["result"]["completionEvaluation"]["stopMatched"],
            json!(true)
        );
        assert!(
            event["run"]["permissionSnapshot"]
                .get("providerOptions")
                .is_none()
        );
        assert!(should_wake_scheduler(event));
        assert_eq!(
            event["run"]["result"],
            run_result(&conn, "run-eval-pub").unwrap()
        );
        let definitions = definition_upserted_for(&events, "auto-eval-pub");
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0]["definition"]["enabled"], json!(false));
        assert_eq!(
            definitions[0]["definition"]["disabledReason"],
            json!("completion")
        );
        assert!(
            definitions[0]["definition"]
                .get("providerOptions")
                .is_none()
        );
        assert_eq!(
            definitions[0]["definition"],
            crate::automation::load_definition_on(&conn, "auto-eval-pub").unwrap()
        );
        let def_pos = events
            .iter()
            .position(|entry| {
                entry["type"] == json!("definition-upserted")
                    && entry["definition"]["id"] == json!("auto-eval-pub")
            })
            .expect("definition event");
        let run_pos = events
            .iter()
            .position(|entry| {
                entry["type"] == json!("run-upserted")
                    && entry["run"]["id"] == json!("run-eval-pub")
            })
            .expect("run event");
        assert!(def_pos < run_pos);

        let deferred_events = drain_subscription(&mut receiver);
        assert!(run_upserted_for(&deferred_events, "run-eval-pub").is_empty());
        assert!(definition_upserted_for(&deferred_events, "auto-eval-pub").is_empty());
    }

    #[test]
    fn completion_evaluation_defer_and_missing_run_publish_no_event() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-eval-defer-pub", "heartbeat", Some("eval-defer-thread"));
        set_completion_policy(&conn, "auto-eval-defer-pub");
        conn.execute(
            "UPDATE automation_definitions SET model_selection_json = \
             '{\"provider\":\"antigravity\",\"model\":\"Gemini 3.5 Flash\"}' \
             WHERE automation_id = 'auto-eval-defer-pub'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_threads (thread_id) VALUES ('eval-defer-thread')",
            [],
        )
        .unwrap();
        insert_completed_run_for_completion(
            &conn,
            "run-eval-defer-pub",
            "auto-eval-defer-pub",
            Some("eval-defer-thread"),
            now,
        );
        let mut receiver = crate::automation::subscribe_events();
        let processed = process_pending_completion_evaluations_with(
            &conn,
            now,
            &provider_disabled_settings(),
            &mut |_input, _prompt, _schema| {
                panic!("provider-disabled completion evaluation must not call textgen")
            },
        )
        .unwrap();
        assert_eq!(processed, 0);
        let events = drain_subscription(&mut receiver);
        assert!(run_upserted_for(&events, "run-eval-defer-pub").is_empty());
        assert_eq!(run_result(&conn, "run-eval-defer-pub"), None);

        record_completion_evaluation(
            &conn,
            "run-eval-missing-pub",
            &json!({"stopMatched": false, "confidence": 0.0, "reason": "none"}),
            false,
            None,
            None,
            now,
        )
        .unwrap();
        let events = drain_subscription(&mut receiver);
        assert!(run_upserted_for(&events, "run-eval-missing-pub").is_empty());
    }

    #[test]
    fn dispatch_start_and_failure_publish_only_after_durable_writes() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-dispatch-pub", "standalone", None);
        insert_deferred_run(
            &conn,
            "run-dispatch-start-pub",
            "auto-dispatch-pub",
            "pending",
            now,
            Some("2026-06-16T10:00:10.000Z"),
            now,
        );
        set_run_snapshot_provider_options(&conn, "run-dispatch-start-pub", now);
        let mut receiver = crate::automation::subscribe_events();
        mark_run_started(
            &conn,
            "run-dispatch-start-pub",
            "run-dispatch-start-pub-thread",
            "run-dispatch-start-pub-message",
            Some("run-dispatch-start-pub-thread-create"),
            "run-dispatch-start-pub-turn",
            now,
        )
        .unwrap();
        let events = drain_subscription(&mut receiver);
        let upserts = run_upserted_for(&events, "run-dispatch-start-pub");
        assert_eq!(upserts.len(), 1);
        assert_eq!(upserts[0]["run"]["status"], json!("running"));
        assert_eq!(upserts[0]["run"]["startedAt"], json!(now));
        assert_eq!(upserts[0]["run"]["deferredUntil"], Value::Null);
        assert!(
            upserts[0]["run"]["permissionSnapshot"]
                .get("providerOptions")
                .is_none()
        );
        assert!(!should_wake_scheduler(&upserts[0]));

        insert_deferred_run(
            &conn,
            "run-dispatch-cancelled-pub",
            "auto-dispatch-pub",
            "cancelled",
            now,
            None,
            now,
        );
        assert!(
            mark_run_started(
                &conn,
                "run-dispatch-cancelled-pub",
                "run-dispatch-cancelled-pub-thread",
                "run-dispatch-cancelled-pub-message",
                Some("run-dispatch-cancelled-pub-thread-create"),
                "run-dispatch-cancelled-pub-turn",
                now,
            )
            .is_err()
        );
        let events = drain_subscription(&mut receiver);
        let cancelled_upserts = run_upserted_for(&events, "run-dispatch-cancelled-pub");
        assert_eq!(cancelled_upserts.len(), 1);
        assert_eq!(cancelled_upserts[0]["run"]["status"], json!("cancelled"));
        assert_eq!(
            cancelled_upserts[0]["run"]["permissionSnapshot"]
                .get("providerOptions"),
            None
        );

        insert_definition(&conn, "auto-dispatch-fail-pub", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions SET stop_after_consecutive_failures = 1 \
             WHERE automation_id = 'auto-dispatch-fail-pub'",
            [],
        )
        .unwrap();
        insert_deferred_run(
            &conn,
            "run-dispatch-fail-pub",
            "auto-dispatch-fail-pub",
            "pending",
            now,
            None,
            now,
        );
        set_run_snapshot_provider_options(&conn, "run-dispatch-fail-pub", now);
        mark_run_dispatch_failed(&conn, "run-dispatch-fail-pub", "boom", now).unwrap();
        let events = drain_subscription(&mut receiver);
        let upserts = run_upserted_for(&events, "run-dispatch-fail-pub");
        assert_eq!(upserts.len(), 2);
        let base_event = &upserts[0];
        assert_eq!(base_event["run"]["status"], json!("failed"));
        assert_eq!(base_event["run"]["result"]["summary"], json!("boom"));
        assert!(
            base_event["run"]["permissionSnapshot"]
                .get("providerOptions")
                .is_none()
        );
        assert!(!should_wake_scheduler(base_event));
        let notice_event = &upserts[1];
        assert_eq!(notice_event["run"]["status"], json!("failed"));
        assert_eq!(
            notice_event["run"]["result"]["summary"],
            json!("boom\n\nAutomation was stopped after 1 consecutive failed runs.")
        );
        assert!(
            notice_event["run"]["permissionSnapshot"]
                .get("providerOptions")
                .is_none()
        );
        assert_eq!(
            notice_event["run"]["result"],
            run_result(&conn, "run-dispatch-fail-pub").unwrap()
        );
        assert!(!should_wake_scheduler(notice_event));
        assert_eq!(definition_upserted_for(&events, "auto-dispatch-fail-pub").len(), 1);
        let base_pos = events
            .iter()
            .position(|entry| {
                entry["type"] == json!("run-upserted")
                    && entry["run"]["id"] == json!("run-dispatch-fail-pub")
                    && entry["run"]["result"]["summary"] == json!("boom")
            })
            .unwrap();
        let def_pos = events
            .iter()
            .position(|entry| {
                entry["type"] == json!("definition-upserted")
                    && entry["definition"]["id"] == json!("auto-dispatch-fail-pub")
            })
            .unwrap();
        let notice_pos = events
            .iter()
            .position(|entry| {
                entry["type"] == json!("run-upserted")
                    && entry["run"]["id"] == json!("run-dispatch-fail-pub")
                    && entry["run"]["result"]["summary"]
                        == json!("boom\n\nAutomation was stopped after 1 consecutive failed runs.")
            })
            .unwrap();
        assert!(base_pos < def_pos);
        assert!(def_pos < notice_pos);

        insert_deferred_run(
            &conn,
            "run-dispatch-terminal-pub",
            "auto-dispatch-fail-pub",
            "succeeded",
            now,
            None,
            now,
        );
        mark_run_dispatch_failed(&conn, "run-dispatch-terminal-pub", "late", now).unwrap();
        let events = drain_subscription(&mut receiver);
        let terminal_upserts = run_upserted_for(&events, "run-dispatch-terminal-pub");
        assert_eq!(terminal_upserts.len(), 1);
        assert_eq!(terminal_upserts[0]["run"]["status"], json!("succeeded"));
    }

    #[test]
    fn scheduled_occurrence_publishes_only_after_commit_and_not_on_rollback() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-fire-pub", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET schedule_json = '{\"type\":\"interval\",\"everySeconds\":300}', next_run_at = ?1 \
             WHERE automation_id = 'auto-fire-pub'",
            params![now],
        )
        .unwrap();
        let automation = load_automation_any(&conn, "auto-fire-pub").unwrap();
        let settings = provider_enabled_settings();
        let mut receiver = crate::automation::subscribe_events();
        let job = fire_occurrence_on(&conn, &automation, now, &settings, "install-salt")
            .unwrap()
            .expect("due occurrence dispatches");
        let events = drain_subscription(&mut receiver);
        let upserts = run_upserted_for(&events, &job.run_id);
        assert_eq!(upserts.len(), 1);
        assert_eq!(upserts[0]["run"]["automationId"], json!("auto-fire-pub"));
        assert_eq!(upserts[0]["run"]["projectId"], json!("project-1"));
        assert_eq!(upserts[0]["run"]["status"], json!("pending"));
        assert_eq!(upserts[0]["run"]["scheduledFor"], json!(now));
        assert!(!should_wake_scheduler(&upserts[0]));
        let stored_status: String = conn
            .query_row(
                "SELECT status FROM automation_runs WHERE run_id = ?1",
                params![job.run_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored_status, "pending");

        insert_definition(&conn, "auto-fire-skip-pub", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET schedule_json = '{\"type\":\"interval\",\"everySeconds\":300}', \
                 misfire_policy = 'skip', next_run_at = '2026-06-16T10:05:00.000Z' \
             WHERE automation_id = 'auto-fire-skip-pub'",
            [],
        )
        .unwrap();
        let automation = load_automation_any(&conn, "auto-fire-skip-pub").unwrap();
        let missed_now = "2026-06-16T10:11:00.000Z";
        assert!(fire_occurrence_on(&conn, &automation, missed_now, &settings, "install-salt")
            .unwrap()
            .is_none());
        let run_id: String = conn
            .query_row(
                "SELECT run_id FROM automation_runs WHERE automation_id = 'auto-fire-skip-pub'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let events = drain_subscription(&mut receiver);
        let upserts = run_upserted_for(&events, &run_id);
        assert_eq!(upserts.len(), 1);
        assert_eq!(upserts[0]["run"]["status"], json!("skipped"));
        assert_eq!(
            upserts[0]["run"]["result"]["outcome"],
            json!("no-findings")
        );
        assert!(!should_wake_scheduler(&upserts[0]));

        insert_definition(&conn, "auto-fire-once-pub", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET schedule_json = '{\"type\":\"once\",\"runAt\":\"2026-06-16T10:00:15.000Z\"}', \
                 next_run_at = '2026-06-16T10:00:15.000Z' \
             WHERE automation_id = 'auto-fire-once-pub'",
            [],
        )
        .unwrap();
        let automation = load_automation_any(&conn, "auto-fire-once-pub").unwrap();
        assert!(
            fire_occurrence_on(
                &conn,
                &automation,
                "2026-06-16T10:00:15.000Z",
                &provider_disabled_settings(),
                "install-salt",
            )
            .unwrap()
            .is_none()
        );
        let run_id: String = conn
            .query_row(
                "SELECT run_id FROM automation_runs WHERE automation_id = 'auto-fire-once-pub'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let events = drain_subscription(&mut receiver);
        let upserts = run_upserted_for(&events, &run_id);
        assert_eq!(upserts.len(), 1);
        assert_eq!(upserts[0]["run"]["status"], json!("pending"));
        assert_eq!(
            upserts[0]["run"]["deferredUntil"],
            json!(retry_after_now("2026-06-16T10:00:15.000Z"))
        );
        assert!(should_wake_scheduler(&upserts[0]));

        insert_definition(&conn, "auto-fire-rollback-pub", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET schedule_json = '{\"type\":\"interval\",\"everySeconds\":300}', \
                 max_iterations = 0, next_run_at = ?1 \
             WHERE automation_id = 'auto-fire-rollback-pub'",
            params![now],
        )
        .unwrap();
        let automation = load_automation_any(&conn, "auto-fire-rollback-pub").unwrap();
        assert!(
            fire_occurrence_on(
                &conn,
                &automation,
                now,
                &provider_disabled_settings(),
                "install-salt",
            )
            .unwrap()
            .is_none()
        );
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_runs WHERE automation_id = 'auto-fire-rollback-pub'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
        let events = drain_subscription(&mut receiver);
        assert!(
            !events.iter().any(|event| {
                event["type"] == json!("run-upserted")
                    && event["run"]["automationId"] == json!("auto-fire-rollback-pub")
            }),
            "rolled-back claim must not publish a run-upserted event"
        );
        assert!(
            definition_upserted_for(&events, "auto-fire-rollback-pub").is_empty(),
            "rolled-back claim must not publish a definition-upserted event"
        );
    }

    #[test]
    fn reconcile_transition_publishes_after_status_write_and_terminal_runs_stay_quiet() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-reconcile-pub", "standalone", None);
        insert_deferred_run(
            &conn,
            "run-reconcile-pub",
            "auto-reconcile-pub",
            "running",
            now,
            None,
            now,
        );
        conn.execute(
            "UPDATE automation_runs SET turn_id = 'turn-reconcile-pub', thread_id = 'thread-reconcile-pub' \
             WHERE run_id = 'run-reconcile-pub'",
            [],
        )
        .unwrap();
        set_run_snapshot_provider_options(&conn, "run-reconcile-pub", now);
        conn.execute(
            "INSERT INTO projection_turns \
             (thread_id, turn_id, state, requested_at, started_at, completed_at) \
             VALUES ('thread-reconcile-pub', 'turn-reconcile-pub', 'completed', ?1, ?1, ?1)",
            params![now],
        )
        .unwrap();

        let mut receiver = crate::automation::subscribe_events();
        reconcile_active_on(&conn, now).unwrap();
        let events = drain_subscription(&mut receiver);
        let upserts = run_upserted_for(&events, "run-reconcile-pub");
        assert_eq!(upserts.len(), 1);
        assert_eq!(upserts[0]["run"]["automationId"], json!("auto-reconcile-pub"));
        assert_eq!(upserts[0]["run"]["status"], json!("succeeded"));
        assert_eq!(upserts[0]["run"]["finishedAt"], json!(now));
        assert!(
            upserts[0]["run"]["permissionSnapshot"]
                .get("providerOptions")
                .is_none()
        );
        assert!(!should_wake_scheduler(&upserts[0]));

        reconcile_active_on(&conn, now).unwrap();
        let events = drain_subscription(&mut receiver);
        assert!(run_upserted_for(&events, "run-reconcile-pub").is_empty());

        insert_definition(&conn, "auto-reconcile-orphan-pub", "standalone", None);
        insert_deferred_run(
            &conn,
            "run-reconcile-orphan-pub",
            "auto-reconcile-orphan-pub",
            "pending",
            now,
            None,
            now,
        );
        conn.execute(
            "UPDATE automation_runs SET created_at = '2000-01-01T00:00:00.000Z', \
                                        updated_at = '2000-01-01T00:00:00.000Z' \
             WHERE run_id = 'run-reconcile-orphan-pub'",
            [],
        )
        .unwrap();
        reconcile_active_on(&conn, now).unwrap();
        let events = drain_subscription(&mut receiver);
        let upserts = run_upserted_for(&events, "run-reconcile-orphan-pub");
        assert_eq!(upserts.len(), 1);
        assert_eq!(upserts[0]["run"]["status"], json!("interrupted"));
        assert_eq!(
            upserts[0]["run"]["error"],
            json!("Automation run was interrupted during recovery.")
        );
        assert_eq!(upserts[0]["run"]["finishedAt"], json!(now));
    }

    #[test]
    fn dedicated_attachment_publishes_once() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-ded-pub", "dedicated", None);
        let mut receiver = crate::automation::subscribe_events();
        assert!(attach_dedicated_thread_on(&conn, "auto-ded-pub", "ded-thread", now).unwrap());
        let events = drain_subscription(&mut receiver);
        let defs = definition_upserted_for(&events, "auto-ded-pub");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0]["definition"]["targetThreadId"], json!("ded-thread"));
        assert_eq!(defs[0]["definition"], crate::automation::load_definition_on(&conn, "auto-ded-pub").unwrap());
        assert!(!attach_dedicated_thread_on(&conn, "auto-ded-pub", "other-thread", now).unwrap());
        let events = drain_subscription(&mut receiver);
        assert!(definition_upserted_for(&events, "auto-ded-pub").is_empty());
    }

    #[test]
    fn scheduled_advance_publishes_sanitized_definition() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        let settings = provider_enabled_settings();
        insert_definition(&conn, "auto-def-adv-pub", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET schedule_json = '{\"type\":\"interval\",\"everySeconds\":300}', \
                 next_run_at = ?1, \
                 provider_options_json = '{\"codex\":{\"apiKey\":\"secret\"}}' \
             WHERE automation_id = 'auto-def-adv-pub'",
            params![now],
        )
        .unwrap();
        let automation = load_automation_any(&conn, "auto-def-adv-pub").unwrap();
        let mut receiver = crate::automation::subscribe_events();
        let job = fire_occurrence_on(&conn, &automation, now, &settings, "salt")
            .unwrap()
            .expect("due occurrence dispatches");
        assert_eq!(job.automation.id, "auto-def-adv-pub");
        let events = drain_subscription(&mut receiver);
        let defs = definition_upserted_for(&events, "auto-def-adv-pub");
        assert_eq!(defs.len(), 1);
        let definition = &defs[0]["definition"];
        assert_eq!(definition["iterationCount"], json!(1));
        assert!(definition.get("providerOptions").is_none());
        assert_eq!(
            definition,
            &crate::automation::load_definition_on(&conn, "auto-def-adv-pub").unwrap()
        );
        assert!(should_wake_scheduler(&defs[0]));
    }

    #[test]
    fn skipped_occurrence_publishes_definition_advance() {
        let conn = test_conn();
        let now = "2026-06-16T10:11:00.000Z";
        let settings = provider_enabled_settings();
        insert_definition(&conn, "auto-def-skip-pub", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET schedule_json = '{\"type\":\"interval\",\"everySeconds\":300}', \
                 misfire_policy = 'skip', \
                 next_run_at = '2026-06-16T10:05:00.000Z' \
             WHERE automation_id = 'auto-def-skip-pub'",
            [],
        )
        .unwrap();
        let automation = load_automation_any(&conn, "auto-def-skip-pub").unwrap();
        let mut receiver = crate::automation::subscribe_events();
        fire_occurrence_on(&conn, &automation, now, &settings, "salt").unwrap();
        let events = drain_subscription(&mut receiver);
        let defs = definition_upserted_for(&events, "auto-def-skip-pub");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0]["definition"]["iterationCount"], json!(0));
        assert_eq!(
            defs[0]["definition"],
            crate::automation::load_definition_on(&conn, "auto-def-skip-pub").unwrap()
        );
    }

    #[test]
    fn one_shot_skip_completion_publishes_definition_disable() {
        let conn = test_conn();
        let now = "2026-06-16T10:11:00.000Z";
        let settings = provider_enabled_settings();
        insert_definition(&conn, "auto-def-once-skip-pub", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET schedule_json = '{\"type\":\"once\",\"runAt\":\"2026-06-16T10:00:15.000Z\"}', \
                 misfire_policy = 'skip', \
                 next_run_at = '2026-06-16T10:00:15.000Z' \
             WHERE automation_id = 'auto-def-once-skip-pub'",
            [],
        )
        .unwrap();
        let automation = load_automation_any(&conn, "auto-def-once-skip-pub").unwrap();
        let mut receiver = crate::automation::subscribe_events();
        fire_occurrence_on(&conn, &automation, now, &settings, "salt").unwrap();
        let events = drain_subscription(&mut receiver);
        let defs = definition_upserted_for(&events, "auto-def-once-skip-pub");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0]["definition"]["enabled"], json!(false));
        assert_eq!(defs[0]["definition"]["disabledReason"], json!("schedule"));
        assert_eq!(defs[0]["definition"]["nextRunAt"], Value::Null);
    }

    #[test]
    fn deferred_one_shot_completion_publishes_definition() {
        let conn = test_conn();
        let scheduled_for = "2026-06-16T10:00:00.000Z";
        let now = "2026-06-16T10:02:00.000Z";
        let settings = provider_enabled_settings();
        insert_definition(&conn, "auto-defer-once-pub", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET schedule_json = '{\"type\":\"once\",\"runAt\":\"2026-06-16T10:00:15.000Z\"}', \
                 provider_options_json = '{\"codex\":{\"apiKey\":\"secret\"}}' \
             WHERE automation_id = 'auto-defer-once-pub'",
            [],
        )
        .unwrap();
        insert_deferred_run(
            &conn,
            "run-defer-once-pub",
            "auto-defer-once-pub",
            "pending",
            scheduled_for,
            Some("2026-06-16T10:01:59.000Z"),
            scheduled_for,
        );
        let mut receiver = crate::automation::subscribe_events();
        let job =
            prepare_deferred_retry_with_settings(&conn, "run-defer-once-pub", now, &settings)
                .unwrap()
                .expect("deferred one-shot dispatches");
        assert_eq!(job.automation.id, "auto-defer-once-pub");
        let events = drain_subscription(&mut receiver);
        let defs = definition_upserted_for(&events, "auto-defer-once-pub");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0]["definition"]["enabled"], json!(false));
        assert_eq!(defs[0]["definition"]["disabledReason"], json!("schedule"));
        assert_eq!(defs[0]["definition"]["nextRunAt"], Value::Null);
        assert!(defs[0]["definition"].get("providerOptions").is_none());
        assert_eq!(
            defs[0]["definition"],
            crate::automation::load_definition_on(&conn, "auto-defer-once-pub").unwrap()
        );

        insert_definition(&conn, "auto-defer-interval-pub", "standalone", None);
        insert_deferred_run(
            &conn,
            "run-defer-interval-pub",
            "auto-defer-interval-pub",
            "pending",
            scheduled_for,
            Some("2026-06-16T10:01:59.000Z"),
            scheduled_for,
        );
        assert!(
            prepare_deferred_retry_with_settings(
                &conn,
                "run-defer-interval-pub",
                now,
                &settings
            )
            .unwrap()
            .is_some()
        );
        let events = drain_subscription(&mut receiver);
        assert!(definition_upserted_for(&events, "auto-defer-interval-pub").is_empty());
    }

    #[test]
    fn due_pass_max_iterations_disable_publishes_definition() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        let settings = provider_enabled_settings();
        insert_definition(&conn, "auto-due-max-pub", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET max_iterations = 1, iteration_count = 1, next_run_at = ?1 \
             WHERE automation_id = 'auto-due-max-pub'",
            params![now],
        )
        .unwrap();
        let mut receiver = crate::automation::subscribe_events();
        let ran = run_due_once_with_settings(&conn, now, "owner", 3, &settings, &mut |_job| {
            Ok(())
        })
        .unwrap();
        assert!(ran);
        let events = drain_subscription(&mut receiver);
        let defs = definition_upserted_for(&events, "auto-due-max-pub");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0]["definition"]["enabled"], json!(false));
        assert_eq!(defs[0]["definition"]["disabledReason"], json!("max-iterations"));
        assert_eq!(
            defs[0]["definition"],
            crate::automation::load_definition_on(&conn, "auto-due-max-pub").unwrap()
        );
    }

    #[test]
    fn failure_consecutive_disable_publishes_definition() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-fail-pub2", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET stop_after_consecutive_failures = 2 \
             WHERE automation_id = 'auto-fail-pub2'",
            [],
        )
        .unwrap();
        insert_deferred_run(
            &conn,
            "run-fail-pub2-1",
            "auto-fail-pub2",
            "pending",
            now,
            None,
            now,
        );
        let mut receiver = crate::automation::subscribe_events();
        mark_run_dispatch_failed(&conn, "run-fail-pub2-1", "first", now).unwrap();
        let events = drain_subscription(&mut receiver);
        assert!(definition_upserted_for(&events, "auto-fail-pub2").is_empty());
        assert_eq!(run_upserted_for(&events, "run-fail-pub2-1").len(), 1);

        insert_deferred_run(
            &conn,
            "run-fail-pub2-2",
            "auto-fail-pub2",
            "pending",
            now,
            None,
            now,
        );
        mark_run_dispatch_failed(&conn, "run-fail-pub2-2", "second", now).unwrap();
        let events = drain_subscription(&mut receiver);
        let defs = definition_upserted_for(&events, "auto-fail-pub2");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0]["definition"]["disabledReason"], json!("failures"));
        assert_eq!(
            defs[0]["definition"],
            crate::automation::load_definition_on(&conn, "auto-fail-pub2").unwrap()
        );
        let upserts = run_upserted_for(&events, "run-fail-pub2-2");
        assert_eq!(upserts.len(), 2);
        assert_eq!(
            upserts[0]["run"]["result"]["summary"],
            json!("second")
        );
        assert_eq!(
            upserts[1]["run"]["result"]["summary"],
            json!("second\n\nAutomation was stopped after 2 consecutive failed runs.")
        );
        let base_pos = events
            .iter()
            .position(|entry| {
                entry["type"] == json!("run-upserted")
                    && entry["run"]["id"] == json!("run-fail-pub2-2")
                    && entry["run"]["result"]["summary"] == json!("second")
            })
            .unwrap();
        let def_pos = events
            .iter()
            .position(|entry| {
                entry["type"] == json!("definition-upserted")
                    && entry["definition"]["id"] == json!("auto-fail-pub2")
            })
            .unwrap();
        let notice_pos = events
            .iter()
            .position(|entry| {
                entry["type"] == json!("run-upserted")
                    && entry["run"]["id"] == json!("run-fail-pub2-2")
                    && entry["run"]["result"]["summary"]
                        == json!("second\n\nAutomation was stopped after 2 consecutive failed runs.")
            })
            .unwrap();
        assert!(base_pos < def_pos);
        assert!(def_pos < notice_pos);
    }

    #[test]
    fn failure_max_iterations_and_terminal_publication() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-fail-max-pub", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET stop_after_consecutive_failures = 3, max_iterations = 1, \
                 iteration_count = 1 \
             WHERE automation_id = 'auto-fail-max-pub'",
            [],
        )
        .unwrap();
        insert_deferred_run(
            &conn,
            "run-fail-max-pub",
            "auto-fail-max-pub",
            "pending",
            now,
            None,
            now,
        );
        let mut receiver = crate::automation::subscribe_events();
        mark_run_dispatch_failed(&conn, "run-fail-max-pub", "boom", now).unwrap();
        let events = drain_subscription(&mut receiver);
        let defs = definition_upserted_for(&events, "auto-fail-max-pub");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0]["definition"]["disabledReason"], json!("max-iterations"));
        assert_eq!(run_upserted_for(&events, "run-fail-max-pub").len(), 1);
        let run_pos = events
            .iter()
            .position(|entry| {
                entry["type"] == json!("run-upserted")
                    && entry["run"]["id"] == json!("run-fail-max-pub")
            })
            .unwrap();
        let def_pos = events
            .iter()
            .position(|entry| {
                entry["type"] == json!("definition-upserted")
                    && entry["definition"]["id"] == json!("auto-fail-max-pub")
            })
            .unwrap();
        assert!(run_pos < def_pos);

        insert_deferred_run(
            &conn,
            "run-fail-max-terminal",
            "auto-fail-max-pub",
            "succeeded",
            now,
            None,
            now,
        );
        mark_run_dispatch_failed(&conn, "run-fail-max-terminal", "late", now).unwrap();
        let events = drain_subscription(&mut receiver);
        let terminal_upserts = run_upserted_for(&events, "run-fail-max-terminal");
        assert_eq!(terminal_upserts.len(), 1);
        assert_eq!(terminal_upserts[0]["run"]["status"], json!("succeeded"));
        assert!(definition_upserted_for(&events, "auto-fail-max-pub").is_empty());
    }

    #[test]
    fn settle_success_failure_reset_publishes_definition() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-settle-reset-pub", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET consecutive_failure_count = 2 \
             WHERE automation_id = 'auto-settle-reset-pub'",
            [],
        )
        .unwrap();
        insert_deferred_run(
            &conn,
            "run-settle-reset-pub",
            "auto-settle-reset-pub",
            "succeeded",
            now,
            None,
            now,
        );
        let mut receiver = crate::automation::subscribe_events();
        settle_run(&conn, "run-settle-reset-pub", "succeeded", now);
        let events = drain_subscription(&mut receiver);
        let defs = definition_upserted_for(&events, "auto-settle-reset-pub");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0]["definition"]["consecutiveFailureCount"], json!(0));
        assert_eq!(
            defs[0]["definition"],
            crate::automation::load_definition_on(&conn, "auto-settle-reset-pub").unwrap()
        );

        settle_run(&conn, "run-settle-reset-pub", "succeeded", now);
        let events = drain_subscription(&mut receiver);
        assert!(definition_upserted_for(&events, "auto-settle-reset-pub").is_empty());
    }

    #[test]
    fn settle_success_max_iterations_publishes_definition() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-settle-max-pub", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET max_iterations = 1, iteration_count = 1 \
             WHERE automation_id = 'auto-settle-max-pub'",
            [],
        )
        .unwrap();
        insert_deferred_run(
            &conn,
            "run-settle-max-pub",
            "auto-settle-max-pub",
            "succeeded",
            now,
            None,
            now,
        );
        let mut receiver = crate::automation::subscribe_events();
        settle_run(&conn, "run-settle-max-pub", "succeeded", now);
        let events = drain_subscription(&mut receiver);
        let defs = definition_upserted_for(&events, "auto-settle-max-pub");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0]["definition"]["disabledReason"], json!("max-iterations"));
        assert_eq!(defs[0]["definition"]["enabled"], json!(false));
    }

    #[test]
    fn settle_failure_auto_disable_publishes_definition() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-settle-fail-pub", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET stop_after_consecutive_failures = 1 \
             WHERE automation_id = 'auto-settle-fail-pub'",
            [],
        )
        .unwrap();
        insert_deferred_run(
            &conn,
            "run-settle-fail-pub",
            "auto-settle-fail-pub",
            "failed",
            now,
            None,
            now,
        );
        let mut receiver = crate::automation::subscribe_events();
        settle_run(&conn, "run-settle-fail-pub", "failed", now);
        let events = drain_subscription(&mut receiver);
        let defs = definition_upserted_for(&events, "auto-settle-fail-pub");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0]["definition"]["disabledReason"], json!("failures"));
        assert_eq!(defs[0]["definition"]["enabled"], json!(false));
    }

    #[test]
    fn settle_failure_counter_without_disable_publishes_nothing() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-settle-count-pub", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET stop_after_consecutive_failures = 3 \
             WHERE automation_id = 'auto-settle-count-pub'",
            [],
        )
        .unwrap();
        insert_deferred_run(
            &conn,
            "run-settle-count-pub",
            "auto-settle-count-pub",
            "failed",
            now,
            None,
            now,
        );
        let mut receiver = crate::automation::subscribe_events();
        settle_run(&conn, "run-settle-count-pub", "failed", now);
        let events = drain_subscription(&mut receiver);
        assert!(definition_upserted_for(&events, "auto-settle-count-pub").is_empty());
        let failures: i64 = conn
            .query_row(
                "SELECT consecutive_failure_count FROM automation_definitions WHERE automation_id = 'auto-settle-count-pub'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(failures, 1);
    }

    #[test]
    fn completion_non_match_does_not_publish_definition() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-eval-nomatch-pub", "standalone", None);
        set_completion_policy(&conn, "auto-eval-nomatch-pub");
        conn.execute(
            "INSERT INTO projection_threads (thread_id) VALUES ('nomatch-thread')",
            [],
        )
        .unwrap();
        insert_completed_run_for_completion(
            &conn,
            "run-eval-nomatch-pub",
            "auto-eval-nomatch-pub",
            Some("nomatch-thread"),
            now,
        );
        let settings = json!({
            "providers": {"codex": {"enabled": true}},
            "textGenerationModelSelection": {"provider": "codex", "model": "gpt-5-codex"}
        });
        let mut receiver = crate::automation::subscribe_events();
        let processed = process_pending_completion_evaluations_with(
            &conn,
            now,
            &settings,
            &mut |_input, _prompt, _schema| {
                CompletionEvaluationAttempt::Evaluated(
                    json!({"stopMatched": true, "confidence": 0.4, "reason": "weak"}),
                )
            },
        )
        .unwrap();
        assert_eq!(processed, 1);
        let events = drain_subscription(&mut receiver);
        assert!(definition_upserted_for(&events, "auto-eval-nomatch-pub").is_empty());
        assert_eq!(run_upserted_for(&events, "run-eval-nomatch-pub").len(), 1);
        let enabled: i64 = conn
            .query_row(
                "SELECT enabled FROM automation_definitions WHERE automation_id = 'auto-eval-nomatch-pub'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(enabled, 1);
    }

    fn state_opener(
        path: std::path::PathBuf,
    ) -> impl FnMut() -> Result<rusqlite::Connection, WsErr> {
        move || {
            rusqlite::Connection::open(&path)
                .map_err(|error| err(format!("could not open test state db: {error}")))
        }
    }

    fn seed_dispatch_automation(
        conn: &rusqlite::Connection,
        automation_id: &str,
        run_id: &str,
        mode: &str,
        worktree_mode: &str,
        risks: &[&str],
        now: &str,
    ) {
        insert_definition(conn, automation_id, mode, None);
        conn.execute(
            "UPDATE automation_definitions \
             SET worktree_mode = ?2, acknowledged_risks_json = ?3 \
             WHERE automation_id = ?1",
            params![automation_id, worktree_mode, json!(risks).to_string()],
        )
        .unwrap();
        insert_deferred_run(conn, run_id, automation_id, "pending", now, None, now);
    }

    fn run_and_definition_state(
        conn: &rusqlite::Connection,
        run_id: &str,
        automation_id: &str,
    ) -> (String, Option<String>, Option<String>, i64, i64, i64, Option<String>) {
        let (run_status, run_thread, run_error): (String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT status, thread_id, error FROM automation_runs WHERE run_id = ?1",
                params![run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        let (enabled, failures, iterations, target): (
            i64,
            i64,
            i64,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT enabled, COALESCE(consecutive_failure_count, 0), \
                        COALESCE(iteration_count, 0), target_thread_id \
                 FROM automation_definitions WHERE automation_id = ?1",
                params![automation_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        (
            run_status,
            run_thread,
            run_error,
            enabled,
            failures,
            iterations,
            target,
        )
    }

    fn relevant_events(
        events: &[Value],
        run_id: &str,
        automation_id: &str,
    ) -> Vec<Value> {
        events
            .iter()
            .filter(|event| {
                (event["type"] == json!("run-upserted") && event["run"]["id"] == json!(run_id))
                    || (event["type"] == json!("definition-upserted")
                        && event["definition"]["id"] == json!(automation_id))
            })
            .cloned()
            .collect()
    }

    struct TestDispatchRuntime {
        db_path: std::path::PathBuf,
        run_id: String,
        cancel_at: String,
        is_repo: bool,
        cancel_on_status: bool,
        cancel_on_create_worktree: bool,
        cancel_on_command_type: Option<String>,
        fail_command_types: HashSet<String>,
        fail_worktree_create: bool,
        setup_error: Option<String>,
        remove_error_on_call: Option<usize>,
        create_result_path: String,
        create_result_ref: String,
        created: Vec<CreateWorktreeRequest>,
        removed: Vec<RemoveWorktreeRequest>,
        setup_calls: Vec<(String, String)>,
        commands: Vec<Value>,
        events: Vec<String>,
    }

    impl TestDispatchRuntime {
        fn new(path: &std::path::Path, run_id: &str) -> Self {
            Self {
                db_path: path.to_path_buf(),
                run_id: run_id.to_string(),
                cancel_at: "2026-06-16T10:00:30.000Z".to_string(),
                is_repo: true,
                cancel_on_status: false,
                cancel_on_create_worktree: false,
                cancel_on_command_type: None,
                fail_command_types: HashSet::new(),
                fail_worktree_create: false,
                setup_error: None,
                remove_error_on_call: None,
                create_result_path: "/tmp/automation-worktree".to_string(),
                create_result_ref: "0123456789abcdef0123456789abcdef01234567".to_string(),
                created: Vec::new(),
                removed: Vec::new(),
                setup_calls: Vec::new(),
                commands: Vec::new(),
                events: Vec::new(),
            }
        }

        fn cancel_run_in_db(&self) {
            let Ok(conn) = rusqlite::Connection::open(&self.db_path) else {
                return;
            };
            let changed = conn
                .execute(
                    "UPDATE automation_runs \
                     SET status = 'cancelled', finished_at = ?2, updated_at = ?2, \
                         deferred_until = NULL, lease_expires_at = NULL, claimed_by = NULL \
                     WHERE run_id = ?1 \
                       AND status IN ('pending', 'claimed', 'running', 'waiting-for-approval')",
                    params![self.run_id, self.cancel_at],
                )
                .unwrap_or(0);
            if changed > 0 {
                crate::automation::publish_run_upserted_for_id(&conn, &self.run_id);
            }
        }
    }

    impl DispatchRuntime for TestDispatchRuntime {
        fn dispatch_command(&mut self, command: &Value) -> Result<(), WsErr> {
            self.commands.push(command.clone());
            let command_type = command
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            self.events.push(format!("command:{command_type}"));
            if self.cancel_on_command_type.as_deref() == Some(command_type.as_str()) {
                self.cancel_run_in_db();
            }
            if self.fail_command_types.contains(&command_type) {
                return Err(err(format!("simulated {command_type} failure")));
            }
            Ok(())
        }

        fn git_status_details(&mut self, _cwd: &str) -> Result<GitStatusDetails, WsErr> {
            self.events.push("git-status".to_string());
            if self.cancel_on_status {
                self.cancel_run_in_db();
            }
            Ok(GitStatusDetails {
                is_repo: self.is_repo,
            })
        }

        fn create_detached_worktree(
            &mut self,
            request: &CreateWorktreeRequest,
        ) -> Result<DetachedWorktree, WsErr> {
            self.events.push("create-worktree".to_string());
            self.created.push(request.clone());
            if self.fail_worktree_create {
                return Err(err("simulated worktree creation failure"));
            }
            let result = DetachedWorktree {
                path: self.create_result_path.clone(),
                ref_name: self.create_result_ref.clone(),
                branch: Some(request.new_branch.clone()),
            };
            if self.cancel_on_create_worktree {
                self.cancel_run_in_db();
            }
            Ok(result)
        }

        fn remove_worktree(&mut self, request: &RemoveWorktreeRequest) -> Result<(), WsErr> {
            self.events.push("remove-worktree".to_string());
            self.removed.push(request.clone());
            if self.remove_error_on_call == Some(self.removed.len()) {
                return Err(err("simulated worktree removal failure"));
            }
            Ok(())
        }

        fn run_worktree_setup_script(
            &mut self,
            command: &str,
            worktree_path: &str,
        ) -> Result<(), WsErr> {
            self.events.push("setup-script".to_string());
            self.setup_calls
                .push((command.to_string(), worktree_path.to_string()));
            if let Some(error) = &self.setup_error {
                return Err(err(error.clone()));
            }
            Ok(())
        }
    }

    fn assert_temporary_branch(branch: &str) {
        let Some(token) = branch.strip_prefix("synara/") else {
            panic!("branch missing synara prefix: {branch}");
        };
        assert_eq!(token.len(), 8, "branch token: {branch}");
        assert!(
            token
                .chars()
                .all(|ch| ch.is_ascii_digit() || ('a'..='f').contains(&ch)),
            "branch token must be lowercase hex: {branch}"
        );
    }

    #[test]
    fn dispatch_cancellation_before_worktree_creation_stops_without_creating_or_dispatching() {
        let path = test_state_file("cancel-before-worktree");
        let automation_id = "auto-dispatch-cancel-before-wt";
        let run_id = "run-dispatch-cancel-before-wt";
        let now = "2026-06-16T10:00:00.000Z";
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            insert_project(&conn, "project-1", "/tmp/project", &json!([]));
            seed_dispatch_automation(
                &conn,
                automation_id,
                run_id,
                "standalone",
                "worktree",
                &[],
                now,
            );
        }
        let automation = {
            let conn = rusqlite::Connection::open(&path).unwrap();
            load_automation_any(&conn, automation_id).unwrap()
        };
        let mut runtime = TestDispatchRuntime::new(&path, run_id);
        runtime.cancel_on_status = true;
        let mut open_state = state_opener(path.clone());
        let mut receiver = crate::automation::subscribe_events();
        let error = dispatch_run_with(
            &mut open_state,
            &mut runtime,
            run_id,
            &automation,
            now,
            now,
        )
        .unwrap_err();
        assert_eq!(
            error.0,
            "Automation run was cancelled before creating the automation worktree."
        );
        assert!(runtime.created.is_empty());
        assert!(runtime.removed.is_empty());
        assert!(runtime.setup_calls.is_empty());
        assert!(runtime.commands.is_empty());
        let events = drain_subscription(&mut receiver);
        let relevant = relevant_events(&events, run_id, automation_id);
        assert!(
            relevant
                .iter()
                .all(|event| event["run"]["status"] != json!("failed")),
            "cancelled dispatch must not publish a failed status"
        );
        assert_eq!(
            relevant.last().map(|event| &event["run"]["status"]),
            Some(&json!("cancelled"))
        );
        let conn = rusqlite::Connection::open(&path).unwrap();
        let (status, _, _, enabled, failures, iterations, _) =
            run_and_definition_state(&conn, run_id, automation_id);
        assert_eq!(status, "cancelled");
        assert_eq!(enabled, 1);
        assert_eq!(failures, 0);
        assert_eq!(iterations, 0);
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn dispatch_cancellation_after_worktree_creation_cleans_up_unattached_worktree() {
        let path = test_state_file("cancel-after-worktree");
        let automation_id = "auto-dispatch-cancel-after-wt";
        let run_id = "run-dispatch-cancel-after-wt";
        let now = "2026-06-16T10:00:00.000Z";
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            insert_project(
                &conn,
                "project-1",
                "/tmp/project",
                &json!([{"name": "setup", "command": "echo setup", "runOnWorktreeCreate": true}]),
            );
            seed_dispatch_automation(
                &conn,
                automation_id,
                run_id,
                "standalone",
                "worktree",
                &[],
                now,
            );
        }
        let automation = {
            let conn = rusqlite::Connection::open(&path).unwrap();
            load_automation_any(&conn, automation_id).unwrap()
        };
        let mut runtime = TestDispatchRuntime::new(&path, run_id);
        runtime.cancel_on_create_worktree = true;
        let mut open_state = state_opener(path.clone());
        let error = dispatch_run_with(
            &mut open_state,
            &mut runtime,
            run_id,
            &automation,
            now,
            now,
        )
        .unwrap_err();
        assert_eq!(
            error.0,
            "Automation run was cancelled before creating the automation thread."
        );
        assert_eq!(runtime.created.len(), 1);
        assert_eq!(runtime.created[0].cwd, "/tmp/project");
        assert_eq!(runtime.created[0].ref_name, "HEAD");
        assert_eq!(runtime.created[0].copy_changes_from, "/tmp/project");
        assert_temporary_branch(&runtime.created[0].new_branch);
        assert_eq!(runtime.removed.len(), 1);
        assert_eq!(
            runtime.removed[0],
            RemoveWorktreeRequest {
                cwd: "/tmp/project".to_string(),
                path: "/tmp/automation-worktree".to_string(),
                force: true,
                reclaim_temporary_branch: true,
            }
        );
        assert!(runtime.setup_calls.is_empty());
        assert!(runtime.commands.is_empty());
        assert_eq!(
            runtime.events,
            vec![
                "git-status".to_string(),
                "create-worktree".to_string(),
                "remove-worktree".to_string(),
            ]
        );
        let conn = rusqlite::Connection::open(&path).unwrap();
        let (status, _, _, enabled, failures, _, _) =
            run_and_definition_state(&conn, run_id, automation_id);
        assert_eq!(status, "cancelled");
        assert_eq!(enabled, 1);
        assert_eq!(failures, 0);
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn dispatch_cancellation_before_thread_create_after_auto_fallback_does_not_cleanup_or_dispatch() {
        let path = test_state_file("cancel-before-thread-create");
        let automation_id = "auto-dispatch-cancel-before-thread";
        let run_id = "run-dispatch-cancel-before-thread";
        let now = "2026-06-16T10:00:00.000Z";
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            insert_project(&conn, "project-1", "/tmp/project", &json!([]));
            seed_dispatch_automation(
                &conn,
                automation_id,
                run_id,
                "standalone",
                "auto",
                &["local-checkout"],
                now,
            );
        }
        let automation = {
            let conn = rusqlite::Connection::open(&path).unwrap();
            load_automation_any(&conn, automation_id).unwrap()
        };
        let mut runtime = TestDispatchRuntime::new(&path, run_id);
        runtime.is_repo = false;
        runtime.cancel_on_status = true;
        let mut open_state = state_opener(path.clone());
        let error = dispatch_run_with(
            &mut open_state,
            &mut runtime,
            run_id,
            &automation,
            now,
            now,
        )
        .unwrap_err();
        assert_eq!(
            error.0,
            "Automation run was cancelled before creating the automation thread."
        );
        assert!(runtime.created.is_empty());
        assert!(runtime.removed.is_empty());
        assert!(runtime.commands.is_empty());
        assert_eq!(runtime.events, vec!["git-status".to_string()]);
        let conn = rusqlite::Connection::open(&path).unwrap();
        let (status, _, _, enabled, failures, _, _) =
            run_and_definition_state(&conn, run_id, automation_id);
        assert_eq!(status, "cancelled");
        assert_eq!(enabled, 1);
        assert_eq!(failures, 0);
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn dispatch_worktree_setup_failure_cleans_up_and_marks_run_failed_in_publication_order() {
        let path = test_state_file("setup-failure");
        let automation_id = "auto-dispatch-setup-fail";
        let run_id = "run-dispatch-setup-fail";
        let now = "2026-06-16T10:00:00.000Z";
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            insert_project(
                &conn,
                "project-1",
                "/tmp/project",
                &json!([
                    {"name": "first", "command": "echo skip", "runOnWorktreeCreate": false},
                    {"name": "setup", "command": "echo setup", "runOnWorktreeCreate": true}
                ]),
            );
            seed_dispatch_automation(
                &conn,
                automation_id,
                run_id,
                "standalone",
                "worktree",
                &[],
                now,
            );
        }
        let automation = {
            let conn = rusqlite::Connection::open(&path).unwrap();
            load_automation_any(&conn, automation_id).unwrap()
        };
        let mut runtime = TestDispatchRuntime::new(&path, run_id);
        runtime.setup_error = Some("setup exploded".to_string());
        let mut open_state = state_opener(path.clone());
        let mut receiver = crate::automation::subscribe_events();
        let error = dispatch_run_with(
            &mut open_state,
            &mut runtime,
            run_id,
            &automation,
            now,
            now,
        )
        .unwrap_err();
        assert_eq!(
            error.0,
            "Automation worktree setup failed: setup exploded"
        );
        assert_eq!(runtime.created.len(), 1);
        assert_eq!(
            runtime.setup_calls,
            vec![("echo setup".to_string(), "/tmp/automation-worktree".to_string())]
        );
        assert_eq!(runtime.removed.len(), 1);
        assert!(runtime.removed[0].force);
        assert!(runtime.removed[0].reclaim_temporary_branch);
        assert_eq!(
            runtime.removed[0].path,
            "/tmp/automation-worktree"
        );
        assert!(runtime.commands.is_empty());
        assert_eq!(
            runtime.events,
            vec![
                "git-status".to_string(),
                "create-worktree".to_string(),
                "setup-script".to_string(),
                "remove-worktree".to_string(),
            ]
        );
        let events = drain_subscription(&mut receiver);
        let relevant = relevant_events(&events, run_id, automation_id);
        let statuses: Vec<Value> = relevant
            .iter()
            .filter(|event| event["type"] == json!("run-upserted"))
            .map(|event| event["run"]["status"].clone())
            .collect();
        assert_eq!(statuses, vec![json!("running"), json!("failed")]);
        let failed_event = relevant
            .iter()
            .rev()
            .find(|event| event["type"] == json!("run-upserted"))
            .unwrap();
        assert_eq!(
            failed_event["run"]["error"],
            json!("Automation worktree setup failed: setup exploded")
        );
        assert_eq!(
            failed_event["run"]["result"]["outcome"],
            json!("needs-attention")
        );
        let conn = rusqlite::Connection::open(&path).unwrap();
        let (status, _, run_error, enabled, failures, iterations, _) =
            run_and_definition_state(&conn, run_id, automation_id);
        assert_eq!(status, "failed");
        assert_eq!(
            run_error.as_deref(),
            Some("Automation worktree setup failed: setup exploded")
        );
        assert_eq!(enabled, 1);
        assert_eq!(failures, 1);
        assert_eq!(iterations, 0);
        let result = run_result(&conn, run_id).unwrap();
        assert_eq!(failed_event["run"]["result"], result);
        assert_eq!(result["summary"], json!("Automation worktree setup failed: setup exploded"));
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn dispatch_thread_create_failure_cleans_up_worktree_and_marks_run_failed() {
        let path = test_state_file("thread-create-failure");
        let automation_id = "auto-dispatch-create-fail";
        let run_id = "run-dispatch-create-fail";
        let now = "2026-06-16T10:00:00.000Z";
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            insert_project(&conn, "project-1", "/tmp/project", &json!([]));
            seed_dispatch_automation(
                &conn,
                automation_id,
                run_id,
                "standalone",
                "worktree",
                &[],
                now,
            );
        }
        let automation = {
            let conn = rusqlite::Connection::open(&path).unwrap();
            load_automation_any(&conn, automation_id).unwrap()
        };
        let mut runtime = TestDispatchRuntime::new(&path, run_id);
        runtime.fail_command_types.insert("thread.create".to_string());
        let mut open_state = state_opener(path.clone());
        let error = dispatch_run_with(
            &mut open_state,
            &mut runtime,
            run_id,
            &automation,
            now,
            now,
        )
        .unwrap_err();
        assert_eq!(error.0, "Failed to create automation thread.");
        assert_eq!(runtime.created.len(), 1);
        assert_eq!(runtime.removed.len(), 1);
        assert_eq!(runtime.removed[0].path, "/tmp/automation-worktree");
        assert_eq!(runtime.commands.len(), 1);
        let create = &runtime.commands[0];
        assert_eq!(create["type"], json!("thread.create"));
        assert_eq!(create["envMode"], json!("worktree"));
        assert_eq!(create["worktreePath"], json!("/tmp/automation-worktree"));
        assert_eq!(create["associatedWorktreePath"], json!("/tmp/automation-worktree"));
        assert_eq!(create["creationSource"], json!("automation_run"));
        assert_eq!(
            create["title"],
            json!("Test automation - 2026-06-16T10:00:00.000Z")
        );
        let conn = rusqlite::Connection::open(&path).unwrap();
        let (status, _, run_error, enabled, failures, _, _) =
            run_and_definition_state(&conn, run_id, automation_id);
        assert_eq!(status, "failed");
        assert_eq!(run_error.as_deref(), Some("Failed to create automation thread."));
        assert_eq!(enabled, 1);
        assert_eq!(failures, 1);
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn dispatch_standalone_worktree_success_runs_setup_before_thread_and_keeps_worktree() {
        let path = test_state_file("worktree-success");
        let automation_id = "auto-dispatch-worktree-success";
        let run_id = "run-dispatch-worktree-success";
        let now = "2026-06-16T10:00:00.000Z";
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            insert_project(
                &conn,
                "project-1",
                "/tmp/project",
                &json!([{"name": "setup", "command": "echo setup", "runOnWorktreeCreate": true}]),
            );
            seed_dispatch_automation(
                &conn,
                automation_id,
                run_id,
                "standalone",
                "worktree",
                &[],
                now,
            );
        }
        let automation = {
            let conn = rusqlite::Connection::open(&path).unwrap();
            load_automation_any(&conn, automation_id).unwrap()
        };
        let mut runtime = TestDispatchRuntime::new(&path, run_id);
        let mut open_state = state_opener(path.clone());
        dispatch_run_with(
            &mut open_state,
            &mut runtime,
            run_id,
            &automation,
            now,
            now,
        )
        .unwrap();
        assert_eq!(runtime.created.len(), 1);
        assert!(runtime.removed.is_empty());
        assert_eq!(runtime.setup_calls.len(), 1);
        assert_eq!(
            runtime.events,
            vec![
                "git-status".to_string(),
                "create-worktree".to_string(),
                "setup-script".to_string(),
                "command:thread.create".to_string(),
                "command:thread.turn.start".to_string(),
            ]
        );
        assert_eq!(runtime.commands.len(), 2);
        let create = &runtime.commands[0];
        let branch = create["branch"].as_str().unwrap();
        assert_temporary_branch(branch);
        assert_eq!(create["envMode"], json!("worktree"));
        assert_eq!(create["worktreePath"], json!("/tmp/automation-worktree"));
        assert_eq!(create["associatedWorktreePath"], json!("/tmp/automation-worktree"));
        assert_eq!(create["associatedWorktreeBranch"], json!(branch));
        assert_eq!(
            create["associatedWorktreeRef"],
            json!("0123456789abcdef0123456789abcdef01234567")
        );
        assert_eq!(runtime.commands[1]["type"], json!("thread.turn.start"));
        let conn = rusqlite::Connection::open(&path).unwrap();
        let (status, run_thread, _, enabled, failures, _, target) =
            run_and_definition_state(&conn, run_id, automation_id);
        assert_eq!(status, "running");
        assert_eq!(run_thread.as_deref(), Some("run-dispatch-worktree-success-thread"));
        assert_eq!(enabled, 1);
        assert_eq!(failures, 0);
        assert_eq!(target, None);
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn dispatch_dedicated_attaches_thread_and_preserves_worktree_after_thread_create() {
        let path = test_state_file("dedicated-attach");
        let automation_id = "auto-dispatch-dedicated-attach";
        let run_id = "run-dispatch-dedicated-attach";
        let now = "2026-06-16T10:00:00.000Z";
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            insert_project(&conn, "project-1", "/tmp/project", &json!([]));
            seed_dispatch_automation(
                &conn,
                automation_id,
                run_id,
                "dedicated",
                "worktree",
                &[],
                now,
            );
        }
        let automation = {
            let conn = rusqlite::Connection::open(&path).unwrap();
            load_automation_any(&conn, automation_id).unwrap()
        };
        let mut runtime = TestDispatchRuntime::new(&path, run_id);
        runtime.fail_command_types.insert("thread.turn.start".to_string());
        let mut open_state = state_opener(path.clone());
        let mut receiver = crate::automation::subscribe_events();
        let error = dispatch_run_with(
            &mut open_state,
            &mut runtime,
            run_id,
            &automation,
            now,
            now,
        )
        .unwrap_err();
        assert_eq!(error.0, "Failed to start automation turn.");
        assert_eq!(runtime.created.len(), 1);
        assert!(
            runtime.removed.is_empty(),
            "a worktree attached by thread.create must not be cleaned up"
        );
        assert_eq!(runtime.commands.len(), 2);
        let create = &runtime.commands[0];
        assert_eq!(create["title"], json!("Test automation"));
        assert!(create.get("creationSource").is_none());
        assert_eq!(create["envMode"], json!("worktree"));
        assert_eq!(create["worktreePath"], json!("/tmp/automation-worktree"));
        let events = drain_subscription(&mut receiver);
        let relevant = relevant_events(&events, run_id, automation_id);
        let def_pos = relevant
            .iter()
            .position(|event| {
                event["type"] == json!("definition-upserted")
                    && event["definition"]["targetThreadId"]
                        == json!("run-dispatch-dedicated-attach-thread")
            })
            .unwrap();
        let failed_pos = relevant
            .iter()
            .position(|event| {
                event["type"] == json!("run-upserted")
                    && event["run"]["status"] == json!("failed")
            })
            .unwrap();
        assert!(
            def_pos < failed_pos,
            "definition attach must be published before the failed dispatch result"
        );
        let conn = rusqlite::Connection::open(&path).unwrap();
        let (status, run_thread, run_error, enabled, failures, _, target) =
            run_and_definition_state(&conn, run_id, automation_id);
        assert_eq!(status, "failed");
        assert_eq!(
            run_thread.as_deref(),
            Some("run-dispatch-dedicated-attach-thread")
        );
        assert_eq!(run_error.as_deref(), Some("Failed to start automation turn."));
        assert_eq!(enabled, 1);
        assert_eq!(failures, 1);
        assert_eq!(target.as_deref(), Some("run-dispatch-dedicated-attach-thread"));
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn dispatch_cancellation_captured_at_thread_create_preserves_attached_worktree() {
        let path = test_state_file("cancel-at-thread-create");
        let automation_id = "auto-dispatch-cancel-at-create";
        let run_id = "run-dispatch-cancel-at-create";
        let now = "2026-06-16T10:00:00.000Z";
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            insert_project(&conn, "project-1", "/tmp/project", &json!([]));
            seed_dispatch_automation(
                &conn,
                automation_id,
                run_id,
                "dedicated",
                "worktree",
                &[],
                now,
            );
        }
        let automation = {
            let conn = rusqlite::Connection::open(&path).unwrap();
            load_automation_any(&conn, automation_id).unwrap()
        };
        let mut runtime = TestDispatchRuntime::new(&path, run_id);
        runtime.cancel_on_command_type = Some("thread.create".to_string());
        let mut open_state = state_opener(path.clone());
        let mut receiver = crate::automation::subscribe_events();
        let error = dispatch_run_with(
            &mut open_state,
            &mut runtime,
            run_id,
            &automation,
            now,
            now,
        )
        .unwrap_err();
        assert_eq!(
            error.0,
            "Automation run was cancelled before starting the automation turn."
        );
        assert_eq!(runtime.created.len(), 1);
        assert!(runtime.removed.is_empty());
        assert_eq!(runtime.commands.len(), 1);
        assert_eq!(runtime.commands[0]["type"], json!("thread.create"));
        let events = drain_subscription(&mut receiver);
        let relevant = relevant_events(&events, run_id, automation_id);
        assert!(
            relevant
                .iter()
                .all(|event| event["run"]["status"] != json!("failed")),
            "a cancelled run must stay cancelled after a lost dispatch race"
        );
        assert_eq!(
            relevant.last().map(|event| &event["run"]["status"]),
            Some(&json!("cancelled"))
        );
        let conn = rusqlite::Connection::open(&path).unwrap();
        let (status, run_thread, run_error, enabled, failures, _, target) =
            run_and_definition_state(&conn, run_id, automation_id);
        assert_eq!(status, "cancelled");
        assert_eq!(
            run_thread.as_deref(),
            Some("run-dispatch-cancel-at-create-thread")
        );
        assert_eq!(run_error, None);
        assert_eq!(enabled, 1);
        assert_eq!(failures, 0);
        assert_eq!(target.as_deref(), Some("run-dispatch-cancel-at-create-thread"));
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn cleanup_unattached_worktree_is_idempotent_and_swallows_remove_failures() {
        let path = test_state_file("cleanup-idempotent");
        let automation_id = "auto-dispatch-cleanup-idempotent";
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            insert_definition(&conn, automation_id, "standalone", None);
            conn.execute(
                "UPDATE automation_definitions SET worktree_mode = 'worktree' \
                 WHERE automation_id = ?1",
                params![automation_id],
            )
            .unwrap();
        }
        let automation = {
            let conn = rusqlite::Connection::open(&path).unwrap();
            load_automation_any(&conn, automation_id).unwrap()
        };
        let project = DispatchProject {
            workspace_root: "/tmp/project".to_string(),
            scripts: json!([]),
        };
        let environment = ThreadEnvironment {
            env_mode: "worktree".to_string(),
            branch: Some("synara/deadbeef".to_string()),
            worktree_path: Some("/tmp/automation-worktree".to_string()),
            associated_worktree_path: Some("/tmp/automation-worktree".to_string()),
            associated_worktree_branch: Some("synara/deadbeef".to_string()),
            associated_worktree_ref: Some("HEAD".to_string()),
        };
        let mut runtime = TestDispatchRuntime::new(&path, "cleanup-run");
        runtime.remove_error_on_call = Some(2);
        cleanup_unattached_worktree(
            &mut runtime,
            &automation,
            "cleanup-run",
            &project,
            &environment,
            "setup-failed",
        );
        cleanup_unattached_worktree(
            &mut runtime,
            &automation,
            "cleanup-run",
            &project,
            &environment,
            "setup-failed",
        );
        assert_eq!(runtime.removed.len(), 2);
        assert!(runtime.removed.iter().all(|request| {
            request.cwd == "/tmp/project"
                && request.path == "/tmp/automation-worktree"
                && request.force
                && request.reclaim_temporary_branch
        }));

        let local_environment = ThreadEnvironment::local();
        cleanup_unattached_worktree(
            &mut runtime,
            &automation,
            "cleanup-run",
            &project,
            &local_environment,
            "setup-failed",
        );
        assert_eq!(
            runtime.removed.len(),
            2,
            "local environments have nothing to clean up"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn dispatch_setup_failure_cleanup_failure_does_not_mask_setup_error() {
        let path = test_state_file("cleanup-failure-swallow");
        let automation_id = "auto-dispatch-cleanup-swallow";
        let run_id = "run-dispatch-cleanup-swallow";
        let now = "2026-06-16T10:00:00.000Z";
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            insert_project(
                &conn,
                "project-1",
                "/tmp/project",
                &json!([{"name": "setup", "command": "echo setup", "runOnWorktreeCreate": true}]),
            );
            seed_dispatch_automation(
                &conn,
                automation_id,
                run_id,
                "standalone",
                "worktree",
                &[],
                now,
            );
        }
        let automation = {
            let conn = rusqlite::Connection::open(&path).unwrap();
            load_automation_any(&conn, automation_id).unwrap()
        };
        let mut runtime = TestDispatchRuntime::new(&path, run_id);
        runtime.setup_error = Some("setup exploded".to_string());
        runtime.remove_error_on_call = Some(1);
        let mut open_state = state_opener(path.clone());
        let error = dispatch_run_with(
            &mut open_state,
            &mut runtime,
            run_id,
            &automation,
            now,
            now,
        )
        .unwrap_err();
        assert_eq!(error.0, "Automation worktree setup failed: setup exploded");
        assert_eq!(runtime.removed.len(), 1);
        let conn = rusqlite::Connection::open(&path).unwrap();
        let (status, _, run_error, _, _, _, _) =
            run_and_definition_state(&conn, run_id, automation_id);
        assert_eq!(status, "failed");
        assert_eq!(
            run_error.as_deref(),
            Some("Automation worktree setup failed: setup exploded")
        );
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }
}
