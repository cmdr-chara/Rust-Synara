//! Automation execution engine, lean slice of upstream AutomationService:
//! a 60s scheduler pass that fires due occurrences and a reconcile pass that
//! settles run rows from turn state. Crash-safety comes from the storage
//! primitives upstream designed: occurrence dedupe via INSERT OR IGNORE on
//! (automation_id, scheduled_for), and the schedule advance is transactional
//! with run creation, so a crash can never duplicate or silently skip an
//! occurrence. Continuation runs reuse the upstream eligibility/deferral
//! helpers, and succeeded heartbeat runs are evaluated by the background
//! completion pass backed by `automation_pending_completion_evaluations`.

use rusqlite::{OptionalExtension, params};
use serde_json::{Map, Value, json};

use crate::automation::{
    AutomationDefinitionData, DEF_LOAD_COLS, HEARTBEAT_DEFER_RETRY_MS, automation_continues_thread,
    continuation_eligibility, continuation_thread_id, definition_from_load_row,
    heartbeat_defer_state, heartbeat_thread_run_state, load_definition_data,
    make_permission_snapshot, parse_iso_ms_opt, provider_disabled_reason,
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

pub fn start() {
    if false {
        return;
    }
    tokio::spawn(async {
        // First pass shortly after boot so due occurrences do not wait a full
        // interval; afterwards the upstream 60s cadence. The interval is a
        // test-only knob so the parity gate can exercise the full fire ->
        // reconcile cycle in seconds rather than minutes.
        let interval_ms: u64 = std::env::var("SYNARA_AUTOMATION_TICK_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(60_000);
        tokio::time::sleep(std::time::Duration::from_millis(interval_ms.min(5_000))).await;
        loop {
            if let Err(e) = tick() {
                eprintln!("automation scheduler tick failed: {}", e.0);
            }
            tokio::time::sleep(std::time::Duration::from_millis(interval_ms)).await;
        }
    });
}

fn tick() -> Result<(), WsErr> {
    due_pass()?;
    manual_pass()?;
    deferred_pass()?;
    reconcile_pass()?;
    completion_pass()?;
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
/// Deferred runs carry `deferred_until` and are owned by `deferred_pass`.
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
    conn.execute(
        "UPDATE automation_runs SET deferred_until = ?2, updated_at = ?3 \
         WHERE run_id = ?1 AND status = 'pending'",
        params![run_id, deferred_until, now],
    )
    .map_err(|e| err(format!("Failed to defer automation run. {e}")))?;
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
    conn.execute(
        "UPDATE automation_definitions \
         SET enabled = 0, next_run_at = NULL, disabled_reason = 'schedule', \
             disabled_at = ?2, updated_at = ?2 \
         WHERE automation_id = ?1",
        params![definition.id, now],
    )
    .map_err(|e| err(format!("Failed to complete deferred one-shot automation. {e}")))?;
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

/// Upstream `retryDeferredRun` for a due pending+deferred_until row.
fn retry_deferred_run(
    conn: &rusqlite::Connection,
    run_id: &str,
    now: &str,
) -> Result<(), WsErr> {
    let Some((automation_id, scheduled_for, stored_thread_id)) = load_deferred_run(conn, run_id)?
    else {
        return Ok(());
    };
    let Some(definition) = load_automation_any(conn, &automation_id) else {
        return Ok(());
    };
    if definition.archived_at.is_some() || !definition.enabled {
        return Ok(());
    }
    if provider_disabled_reason(&definition).is_some() {
        set_run_deferred(conn, run_id, &retry_after_now(now), now)?;
        return Ok(());
    }
    if !automation_continues_thread(&definition.mode) {
        let planned_thread_id = stored_thread_id.unwrap_or_else(|| format!("{run_id}-thread"));
        if !reserve_deferred_run(conn, run_id, &planned_thread_id, now)? {
            return Ok(());
        }
        complete_deferred_one_shot(conn, &definition, now)?;
        dispatch_run(run_id, &definition, &scheduled_for, now)?;
        return Ok(());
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
        return Ok(());
    }
    let Some(thread_id) = continuation else {
        mark_run_skipped(
            conn,
            run_id,
            "Heartbeat target thread was not found.",
            now,
        )?;
        complete_deferred_one_shot(conn, &definition, now)?;
        return Ok(());
    };
    if !reserve_deferred_run(conn, run_id, &thread_id, now)? {
        set_run_deferred(conn, run_id, &deferred_until, now)?;
        return Ok(());
    }
    complete_deferred_one_shot(conn, &definition, now)?;
    dispatch_run(run_id, &definition, &scheduled_for, now)?;
    Ok(())
}

/// Retry deferred continuation runs whose cooldown elapsed. The dispatch path
/// re-defers them when the target thread is still busy, so a permanently busy
/// heartbeat neither fires nor dies — same destination upstream reaches.
fn deferred_pass() -> Result<(), WsErr> {
    let now = iso_now();
    let due: Vec<(String, String)> = {
        let conn = open_state_rw()?;
        let mut stmt = conn
            .prepare(
                "SELECT runs.run_id, runs.automation_id FROM automation_runs runs \
                 INNER JOIN automation_definitions definitions \
                   ON definitions.automation_id = runs.automation_id \
                 WHERE runs.status = 'pending' \
                   AND runs.deferred_until IS NOT NULL \
                   AND runs.deferred_until <= ?1 \
                   AND definitions.enabled = 1 \
                   AND definitions.archived_at IS NULL \
                 ORDER BY runs.deferred_until ASC, runs.created_at ASC, runs.run_id ASC \
                 LIMIT 50",
            )
            .map_err(|e| err(format!("automation deferred scan: {e}")))?;
        stmt.query_map(params![now], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| err(format!("automation deferred scan: {e}")))?
        .filter_map(|r| r.ok())
        .collect()
    };
    for (run_id, _automation_id) in due {
        let conn = open_state_rw()?;
        if let Err(e) = retry_deferred_run(&conn, &run_id, &now) {
            eprintln!(
                "automation deferred dispatch failed for {}: {}",
                run_id, e.0
            );
        }
    }
    Ok(())
}

/// Fire every due occurrence: transactional run-insert + schedule advance,
/// then dispatch the thread/turn for fresh runs only.
fn due_pass() -> Result<(), WsErr> {
    let now = iso_now();
    let due: Vec<DueAutomation> = {
        let conn = open_state_rw()?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {DEF_LOAD_COLS} FROM automation_definitions \
                 WHERE enabled = 1 AND archived_at IS NULL \
                   AND next_run_at IS NOT NULL AND next_run_at <= ?1 \
                   AND NOT ( \
                     mode = 'heartbeat' AND EXISTS ( \
                       SELECT 1 FROM automation_runs deferred_runs \
                       WHERE deferred_runs.automation_id = automation_definitions.automation_id \
                         AND deferred_runs.status = 'pending' \
                         AND deferred_runs.deferred_until IS NOT NULL \
                     ) \
                   )"
            ))
            .map_err(|e| err(format!("automation due scan: {e}")))?;
        let rows = stmt
            .query_map(params![now], definition_from_load_row)
            .map_err(|e| err(format!("automation due scan: {e}")))?;
        rows.filter_map(|r| r.ok()).collect()
    };

    for automation in due {
        if let Some(max_iterations) = automation.max_iterations
            && automation.iteration_count >= max_iterations
        {
            if let Ok(conn) = open_state_rw() {
                let _ = conn.execute(
                    "UPDATE automation_definitions \
                     SET enabled = 0, next_run_at = NULL, disabled_reason = 'max-iterations', \
                         disabled_at = ?2, updated_at = ?2 \
                     WHERE automation_id = ?1 AND enabled = 1 AND archived_at IS NULL",
                    params![automation.id, now],
                );
            }
            continue;
        }
        if let Err(e) = fire_occurrence(&automation, &now) {
            eprintln!(
                "automation occurrence failed for {}: {}",
                automation.id, e.0
            );
        }
    }
    Ok(())
}

fn fire_occurrence(automation: &DueAutomation, now: &str) -> Result<(), WsErr> {
    let scheduled_for = automation.next_run_at.clone().unwrap_or_else(|| now.to_string());
    // Advance the schedule past NOW (coalescing downtime), never replaying
    // missed occurrences — upstream computeNextAutomationRunAtAfter.
    let next = crate::automation_schedule::compute_next_run_at_after(
        &automation.schedule,
        &scheduled_for,
        now,
        None,
    )
    .unwrap_or(None);

    let run_id = uuid_v4();
    let conn = open_state_rw()?;
    let continuation = continuation_thread_id(automation);
    let (eligibility_reason, expired) = if let Some(thread_id) = &continuation {
        let (active_runs, pending_completion_evaluations) =
            heartbeat_thread_run_state(&conn, thread_id)?;
        let reason = if active_runs > 0 {
            Some("Target thread has an active automation run.".to_string())
        } else if pending_completion_evaluations > 0 {
            Some("Target thread has a pending automation stop evaluation.".to_string())
        } else {
            continuation_eligibility(&conn, automation, now)?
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
    if inserted == 0 {
        // Occurrence already exists — a retry or a duplicate pass must not
        // double-fire. The schedule was advanced transactionally with the
        // original insert, so nothing to do.
        tx.rollback().ok();
        return Ok(());
    }
    let updated = tx
        .execute(
            "UPDATE automation_definitions \
             SET iteration_count = iteration_count + 1, updated_at = ?2 \
             WHERE automation_id = ?1 \
               AND archived_at IS NULL \
               AND enabled = 1 \
               AND updated_at = ?3 \
               AND (max_iterations IS NULL OR iteration_count < max_iterations)",
            params![automation.id, now, automation.updated_at],
        )
        .map_err(|e| err(format!("automation claim: {e}")))?;
    if updated != 1 {
        tx.rollback().ok();
        return Ok(());
    }
    let schedule_type = automation
        .schedule
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("");
    if schedule_type == "once" && (skipped_reason.is_some() || (eligibility_reason.is_none() && next.is_none())) {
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
    drop(conn);

    // Dispatch outside the transaction: thread/turn creation is engine work.
    if eligibility_reason.is_none() {
        dispatch_run(&run_id, automation, &scheduled_for, now)?;
    }
    Ok(())
}

fn dispatch_run(
    run_id: &str,
    automation: &DueAutomation,
    scheduled_for: &str,
    now: &str,
) -> Result<(), WsErr> {
    // Dedicated and heartbeat automations continue their target thread;
    // standalone (and the first run of a dedicated one) create a fresh thread.
    let continuation = continuation_thread_id(automation);
    let thread_id = continuation
        .clone()
        .unwrap_or_else(|| format!("{run_id}-thread"));

    if continuation.is_none() {
        // upstream: dedicated/heartbeat threads are titled for the automation itself;
        // per-run standalone threads get "name - <iso>", plain hyphen, raw ISO.
        let owns_thread = automation.mode != "standalone";
        let title = if owns_thread {
            automation.name.clone()
        } else {
            format!("{} - {}", automation.name, scheduled_for)
        };
        let mut create = json!({
            "type": "thread.create",
            "commandId": format!("{run_id}-thread-create"),
            "threadId": thread_id,
            "projectId": automation.project_id,
            "title": title,
            "createdAt": now,
            "modelSelection": automation.model_selection,
            "runtimeMode": automation.runtime_mode,
            "interactionMode": automation.interaction_mode,
        });
        if !owns_thread {
            create["creationSource"] = json!("automation_run");
        }
        let obj = create.as_object().expect("object");
        crate::orchestration_engine::handle(
            "orchestration.dispatchCommand",
            &Value::Object(obj.clone()),
        )
        .map_err(|e| err(format!("automation thread create: {}", e.0)))?;
        // A dedicated automation adopts its first thread as the continuation target.
        if automation.mode != "standalone" {
            if let Ok(conn) = open_state_rw() {
                let _ = conn.execute(
                    "UPDATE automation_definitions SET target_thread_id = ?2, updated_at = ?3 WHERE automation_id = ?1 AND target_thread_id IS NULL",
                    params![automation.id, thread_id, now],
                );
            }
        }
    }

    let turn = json!({
        "type": "thread.turn.start",
        "commandId": format!("{run_id}-turn-start"),
        "threadId": thread_id,
        "createdAt": now,
        "dispatchMode": "queue",
        "dispatchOrigin": "automation",
        "runtimeMode": automation.runtime_mode,
        "interactionMode": automation.interaction_mode,
        "modelSelection": automation.model_selection,
        "message": {
            "messageId": format!("{run_id}-message"),
            "text": automation.prompt,
            "attachments": [],
        },
    });
    let obj = turn.as_object().expect("object");
    crate::orchestration_engine::handle(
        "orchestration.dispatchCommand",
        &Value::Object(obj.clone()),
    )
    .map_err(|e| err(format!("automation turn start: {}", e.0)))?;

    // The turn id is the active turn of the thread just started; the engine
    // derives it, so read it back rather than inventing it.
    let conn = open_state_rw()?;
    // The turn row does not exist yet: the engine consumes the queued message
    // asynchronously and only then inserts projection_turns. Reconcile adopts
    // the turn through pending_message_id = message_id once it appears — the
    // same derivation chain upstream uses (deriveAutomationRunIds).
    conn.execute(
        "UPDATE automation_runs SET thread_id = ?2, status = 'running', deferred_until = NULL, started_at = ?3, updated_at = ?3 WHERE run_id = ?1",
        params![run_id, thread_id, now],
    )
    .map_err(|e| err(format!("automation run dispatch mark: {e}")))?;
    Ok(())
}

/// Settle active runs from the state of their turn: completed/failed/
/// interrupted mirror the turn; a run whose turn evidence vanished is
/// interrupted exactly like upstream recovery.
fn reconcile_pass() -> Result<(), WsErr> {
    let now = iso_now();
    let conn = open_state_rw()?;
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
            if age_ms > 90_000 {
                let _ = conn.execute(
                    "UPDATE automation_runs SET status = 'interrupted', finished_at = ?2, updated_at = ?2,
                     error = 'Automation run was interrupted during recovery.' WHERE run_id = ?1",
                    params![run_id, now],
                );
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
            let _ = conn.execute(
                "UPDATE automation_runs SET status = ?2, finished_at = ?3, updated_at = ?3 WHERE run_id = ?1",
                params![run_id, status, now],
            );
            settle_run(&conn, &run_id, status, &now);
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
            let _ = conn.execute(
                "UPDATE automation_definitions \
                 SET consecutive_failure_count = 0, updated_at = ?2 \
                 WHERE automation_id = ?1 AND enabled = 1 AND archived_at IS NULL \
                   AND consecutive_failure_count <> 0",
                params![automation_id, now],
            );
        }
        if max_iterations.is_some_and(|max| max > 0 && iterations >= max) {
            let _ = conn.execute(
                "UPDATE automation_definitions \
                 SET enabled = 0, next_run_at = NULL, disabled_reason = 'max-iterations', \
                     disabled_at = ?2, updated_at = ?2 \
                 WHERE automation_id = ?1 AND enabled = 1 AND archived_at IS NULL",
                params![automation_id, now],
            );
            eprintln!("automation {} disabled: max-iterations", automation_id);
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
        let _ = conn.execute(
            "UPDATE automation_definitions \
             SET enabled = 0, next_run_at = NULL, disabled_reason = 'failures', \
                 disabled_at = ?2, updated_at = ?2 \
             WHERE automation_id = ?1 AND enabled = 1 AND archived_at IS NULL",
            params![automation_id, now],
        );
        eprintln!("automation {} disabled: failures", automation_id);
    } else if max_iterations.is_some_and(|max| max > 0 && iterations >= max) {
        let _ = conn.execute(
            "UPDATE automation_definitions \
             SET enabled = 0, next_run_at = NULL, disabled_reason = 'max-iterations', \
                 disabled_at = ?2, updated_at = ?2 \
             WHERE automation_id = ?1 AND enabled = 1 AND archived_at IS NULL",
            params![automation_id, now],
        );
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
    conn.execute(
        "UPDATE automation_runs SET result_json = ?2, updated_at = ?3 WHERE run_id = ?1",
        params![run_id, Value::Object(base).to_string(), now],
    )
    .map_err(|e| err(format!("Failed to update automation run result. {e}")))?;
    Ok(())
}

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
}

fn process_pending_completion_evaluations(
    conn: &rusqlite::Connection,
    now: &str,
) -> Result<usize, WsErr> {
    let pending: Vec<PendingCompletionRun> = {
        let mut stmt = conn
            .prepare(
                "SELECT runs.run_id, runs.automation_id, runs.thread_id, runs.turn_id, \
                        runs.message_id, definitions.name, definitions.prompt, \
                        COALESCE(definitions.completion_policy_json, '{\"type\":\"none\"}'), \
                        COALESCE(definitions.updated_at, definitions.created_at, '') \
                 FROM automation_pending_completion_evaluations pending \
                 INNER JOIN automation_runs runs ON runs.run_id = pending.run_id \
                 INNER JOIN automation_definitions definitions \
                   ON definitions.automation_id = runs.automation_id \
                 ORDER BY pending.finished_at ASC, pending.run_id ASC \
                 LIMIT 100",
            )
            .map_err(|e| err(format!("Failed to list pending stop evaluations. {e}")))?;
        let rows = stmt
            .query_map([], |row| {
                let policy_json: String = row.get(7)?;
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
                })
            })
            .map_err(|e| err(format!("Failed to list pending stop evaluations. {e}")))?;
        rows.filter_map(|row| row.ok()).collect()
    };
    let mut completed = 0;
    for run in pending {
        if run.policy.get("type").and_then(Value::as_str) != Some("ai-evaluated") {
            continue;
        }
        let Some(stop_when) = run.policy.get("stopWhen").and_then(Value::as_str) else {
            continue;
        };
        let threshold = run
            .policy
            .get("confidenceThreshold")
            .and_then(Value::as_f64)
            .unwrap_or(1.0);
        evaluate_pending_completion(conn, &run, stop_when, threshold, now);
        completed += 1;
    }
    Ok(completed)
}

fn completion_pass() -> Result<(), WsErr> {
    let conn = open_state_rw()?;
    let now = iso_now();
    process_pending_completion_evaluations(&conn, &now)?;
    Ok(())
}

fn evaluate_pending_completion(
    conn: &rusqlite::Connection,
    run: &PendingCompletionRun,
    stop_when: &str,
    threshold: f64,
    now: &str,
) {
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
        return;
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
        return;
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
            Err(_) => return,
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

    let (stop_matched, confidence, reason) =
        match crate::textgen::claude_json_generate(&eval_prompt, &schema, None) {
            Ok(value) => (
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
                normalize_reason(
                    value
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                ),
            ),
            Err(error) => {
                let reason = normalize_reason(&format!("Stop check failed: {}", error.0));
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
                return;
            }
        };
    let raw_evaluation = json!({
        "stopMatched": stop_matched,
        "confidence": confidence,
        "reason": reason,
    });

    let current_definition: Option<(String, bool, Option<String>, Value)> = conn
        .query_row(
            "SELECT COALESCE(updated_at, created_at, ''), enabled, archived_at, \
                    COALESCE(completion_policy_json, '{\"type\":\"none\"}') \
             FROM automation_definitions WHERE automation_id = ?1",
            params![run.automation_id],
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
    let policy_still_current = current_definition
        .as_ref()
        .is_some_and(|(updated_at, enabled, archived_at, policy)| {
            *updated_at == run.original_updated_at
                && *enabled
                && archived_at.is_none()
                && same_ai_completion_policy(policy, &run.policy)
        });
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
        return;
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
        return;
    }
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

    fn test_conn() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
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
            );",
        )
        .unwrap();
        conn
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

        retry_deferred_run(&conn, "run-deferred", now).unwrap();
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
        retry_deferred_run(&conn, "run-deferred", expired).unwrap();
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
        retry_deferred_run(&conn, "run-paused", now).unwrap();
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
}
