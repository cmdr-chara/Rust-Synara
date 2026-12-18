use super::{
    Connection, Map, OptionalExtension, Value, iso_now_ms, json, latest_turn, open_state_rw,
    params, session_set_recovery_on, settle_orphaned_streaming_messages, thread_activity_append_on,
};

// ---- startup crash recovery ----
//
// At boot no provider process can be alive, so any turn still projected as
// `running` (or any session still projected as active) belongs to a server
// that died mid-turn. Upstream `startupTurnReconciliation` plans the same
// cleanup from the post-bootstrap read model: stale pending-request failure
// activities, streaming-message completion, then a terminal
// `thread.session.set` that closes the open turn as interrupted. Rune replays
// those same upstream-shaped commands/events through its own projection
// writers. Auto-resume of the interrupted work is the upstream
// `thread.turn.resume` continuation flow and is intentionally not part of this
// sweep.
pub fn recover_orphaned_turns() -> Vec<String> {
    let Ok(conn) = open_state_rw() else {
        return Vec::new();
    };
    if conn.execute_batch("PRAGMA busy_timeout = 5000;").is_err() {
        return Vec::new();
    }
    let now = iso_now_ms();
    recover_orphaned_turns_at(&conn, &now)
}

struct RecoverySessionRow {
    status: String,
    provider_name: Option<String>,
    runtime_mode: Option<String>,
    active_turn_id: Option<String>,
    last_error: Option<String>,
}

fn load_recovery_session(conn: &Connection, thread_id: &str) -> Option<RecoverySessionRow> {
    conn.query_row(
        "SELECT status, provider_name, runtime_mode, active_turn_id, last_error \
         FROM projection_thread_sessions WHERE thread_id = ?1",
        params![thread_id],
        |r| {
            Ok(RecoverySessionRow {
                status: r.get(0)?,
                provider_name: r.get(1)?,
                runtime_mode: r.get(2)?,
                active_turn_id: r.get(3)?,
                last_error: r.get(4)?,
            })
        },
    )
    .optional()
    .ok()
    .flatten()
}

fn load_recovery_default_runtime_mode(conn: &Connection, thread_id: &str) -> String {
    conn.query_row(
        "SELECT runtime_mode FROM projection_threads WHERE thread_id = ?1",
        params![thread_id],
        |r| r.get::<_, Option<String>>(0),
    )
    .ok()
    .flatten()
    .filter(|mode| !mode.is_empty())
    .unwrap_or_else(|| "full-access".to_string())
}

fn recovery_session_active_turn(session: Option<&RecoverySessionRow>) -> Option<&str> {
    session
        .and_then(|row| row.active_turn_id.as_deref())
        .filter(|value| !value.is_empty())
}

/// Upstream `threadHasInFlightTurn` over projection rows: session
/// starting/running, a non-error active turn, or a latest bound turn whose
/// state collapses to `running`.
fn recovery_thread_has_in_flight(
    session: Option<&RecoverySessionRow>,
    latest_turn_state: Option<&str>,
) -> bool {
    let active_turn = recovery_session_active_turn(session);
    if let Some(row) = session {
        if (row.status != "error" && active_turn.is_some())
            || row.status == "starting"
            || row.status == "running"
        {
            return true;
        }
    }
    latest_turn_state.is_some_and(|state| !matches!(state, "completed" | "interrupted" | "error"))
}

fn recovery_has_dangling_active_turn(
    session: Option<&RecoverySessionRow>,
    has_in_flight_turn: bool,
) -> bool {
    !has_in_flight_turn && recovery_session_active_turn(session).is_some()
}

pub(super) fn plan_stale_pending_request_activity_command(
    command_prefix: &str,
    thread_id: &str,
    interaction_kind: &str,
    request_id: &str,
    lifecycle_generation: Option<&str>,
    now: &str,
) -> Map<String, Value> {
    let request_kind = if interaction_kind == "approval" {
        "approval"
    } else {
        "user-input"
    };
    let command_key = format!("{command_prefix}:{thread_id}:{request_kind}:{request_id}:{now}");
    let detail = format!(
        "Stale pending {request_kind} request: {request_id}. \
         Provider callback state does not survive app restarts or recovered sessions. \
         Restart the turn to continue."
    );
    let (kind, summary) = if request_kind == "approval" {
        (
            "provider.approval.respond.failed",
            "Provider approval response failed",
        )
    } else {
        (
            "provider.user-input.respond.failed",
            "Provider user input response failed",
        )
    };
    let mut payload = Map::new();
    payload.insert("detail".into(), json!(detail));
    payload.insert("requestId".into(), json!(request_id));
    if let Some(generation) = lifecycle_generation.filter(|value| !value.is_empty()) {
        payload.insert("lifecycleGeneration".into(), json!(generation));
    }
    let mut activity = Map::new();
    activity.insert("id".into(), json!(command_key));
    activity.insert("tone".into(), json!("error"));
    activity.insert("kind".into(), json!(kind));
    activity.insert("summary".into(), json!(summary));
    activity.insert("payload".into(), Value::Object(payload));
    activity.insert("turnId".into(), Value::Null);
    activity.insert("createdAt".into(), json!(now));
    let mut command = Map::new();
    command.insert("type".into(), json!("thread.activity.append"));
    command.insert("commandId".into(), json!(command_key));
    command.insert("threadId".into(), json!(thread_id));
    command.insert("activity".into(), Value::Object(activity));
    command.insert("createdAt".into(), json!(now));
    command
}

fn plan_recovery_session_set_command(plan: &RecoveryTurnPlan, now: &str) -> Map<String, Value> {
    let session = plan.session.as_ref();
    let (command_id, status, last_error) = if plan.in_flight {
        (
            format!("restart-reconcile:{}:{now}", plan.thread_id),
            "interrupted".to_string(),
            Value::Null,
        )
    } else {
        let status = session
            .map(|row| row.status.as_str())
            .filter(|status| !status.is_empty())
            .unwrap_or("interrupted")
            .to_string();
        let last_error = session
            .and_then(|row| row.last_error.clone())
            .map(Value::String)
            .unwrap_or(Value::Null);
        (
            format!("restart-reconcile-active-turn:{}:{now}", plan.thread_id),
            status,
            last_error,
        )
    };
    let provider_name = session
        .and_then(|row| row.provider_name.clone())
        .map(Value::String)
        .unwrap_or(Value::Null);
    let runtime_mode = session
        .and_then(|row| row.runtime_mode.clone())
        .filter(|mode| !mode.is_empty())
        .unwrap_or_else(|| plan.default_runtime_mode.clone());
    let session_payload = json!({
        "threadId": plan.thread_id,
        "status": status,
        "providerName": provider_name,
        "runtimeMode": runtime_mode,
        "activeTurnId": null,
        "lastError": last_error,
        "updatedAt": now,
    });
    let mut command = Map::new();
    command.insert("type".into(), json!("thread.session.set"));
    command.insert("commandId".into(), json!(command_id));
    command.insert("threadId".into(), json!(plan.thread_id));
    command.insert("session".into(), session_payload);
    command.insert("createdAt".into(), json!(now));
    command
}

struct RecoveryTurnPlan {
    thread_id: String,
    default_runtime_mode: String,
    session: Option<RecoverySessionRow>,
    in_flight: bool,
}

pub(super) fn recover_orphaned_turns_at(conn: &Connection, now: &str) -> Vec<String> {
    let unsettled_interactions: Vec<(String, String, String, Option<String>)> = conn
        .prepare(
            "SELECT thread_id, interaction_kind, request_id, lifecycle_generation \
             FROM projection_pending_interactions WHERE status <> 'confirmed' \
             ORDER BY thread_id ASC, created_at ASC, interaction_kind ASC, request_id ASC",
        )
        .and_then(|mut stmt| {
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                })?
                .filter_map(|row| row.ok())
                .collect::<Vec<_>>();
            Ok(rows)
        })
        .unwrap_or_default();

    let mut candidates: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let session_threads: Vec<String> = conn
        .prepare(
            "SELECT DISTINCT thread_id FROM projection_thread_sessions \
             WHERE status IN ('starting', 'running') \
                OR (active_turn_id IS NOT NULL AND active_turn_id <> '')",
        )
        .and_then(|mut stmt| {
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .filter_map(|row| row.ok())
                .collect::<Vec<_>>();
            Ok(rows)
        })
        .unwrap_or_default();
    for thread_id in session_threads {
        candidates.insert(thread_id);
    }
    let turn_threads: Vec<String> = conn
        .prepare(
            "SELECT DISTINCT thread_id FROM projection_turns \
             WHERE state = 'running' \
                OR (turn_id IS NOT NULL AND turn_id <> '' \
                    AND state NOT IN ('completed', 'interrupted', 'error'))",
        )
        .and_then(|mut stmt| {
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .filter_map(|row| row.ok())
                .collect::<Vec<_>>();
            Ok(rows)
        })
        .unwrap_or_default();
    for thread_id in turn_threads {
        candidates.insert(thread_id);
    }
    for (thread_id, ..) in &unsettled_interactions {
        candidates.insert(thread_id.clone());
    }

    let mut plans: Vec<RecoveryTurnPlan> = Vec::new();
    for thread_id in candidates {
        let session = load_recovery_session(conn, &thread_id);
        let latest_turn_state = latest_turn(conn, &thread_id).map(|(_, state, _)| state);
        let in_flight =
            recovery_thread_has_in_flight(session.as_ref(), latest_turn_state.as_deref());
        let dangling = recovery_has_dangling_active_turn(session.as_ref(), in_flight);
        if !in_flight && !dangling {
            continue;
        }
        plans.push(RecoveryTurnPlan {
            default_runtime_mode: load_recovery_default_runtime_mode(conn, &thread_id),
            thread_id,
            session,
            in_flight,
        });
    }

    // 1. Finalize orphaned streaming assistant messages first, through the
    // normal assistant.complete command and thread.message-sent event path.
    for plan in &plans {
        let _ = settle_orphaned_streaming_messages(conn, &plan.thread_id, now);
    }

    // 2. Settle stale pending approval/user-input interactions through
    // upstream-shaped thread.activity.append commands. The activity
    // projection moves each row to terminal confirmed and refreshes counts.
    for (thread_id, interaction_kind, request_id, lifecycle_generation) in &unsettled_interactions {
        let command = plan_stale_pending_request_activity_command(
            "restart-reconcile",
            thread_id,
            interaction_kind,
            request_id,
            lifecycle_generation.as_deref(),
            now,
        );
        let _ = thread_activity_append_on(conn, &command);
    }

    // 3. Emit terminal thread.session.set events after the activity events.
    // The session projection closes the newest still-open bound turn as
    // interrupted (or preserves a terminal error session for a dangling
    // active-turn pointer); unbound queued turns stay pending.
    for plan in &plans {
        let command = plan_recovery_session_set_command(plan, now);
        let _ = session_set_recovery_on(conn, &command);
    }

    plans
        .iter()
        .filter(|plan| plan.in_flight)
        .map(|plan| plan.thread_id.clone())
        .collect()
}

#[cfg(test)]
mod startup_reconciliation_tests;
