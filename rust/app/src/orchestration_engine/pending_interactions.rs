use super::{
    Connection, Map, OptionalExtension, Value, WsErr, append_activity_projection, commit_events,
    err, iso_from_ms, iso_ms, iso_now_ms, json, open_state_rw, out_event, params,
    plan_stale_pending_request_activity_command, thread_activity_append_on, update_projection,
    uuid_v4,
};

fn is_stale_pending_request_detail(detail: &str) -> bool {
    let normalized = detail.to_lowercase();
    [
        "stale pending approval request",
        "stale pending user-input request",
        "unknown pending approval request",
        "unknown pending permission request",
        "unknown pending user-input request",
        "stale pending user input request",
        "unknown pending user input request",
    ]
    .iter()
    .any(|marker| normalized.contains(marker))
}

fn refresh_pending_interaction_shell_counts(
    conn: &Connection,
    thread_id: &str,
    updated_at: &str,
) -> Result<(), WsErr> {
    let count_for = |kind: &str| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM projection_pending_interactions \
             WHERE thread_id = ?1 AND interaction_kind = ?2 \
               AND status IN ('pending', 'retryable')",
            params![thread_id, kind],
            |r| r.get(0),
        )
        .unwrap_or(0)
    };
    let approvals = count_for("approval");
    let user_inputs = count_for("userInput");
    conn.execute(
        "UPDATE projection_threads \
         SET pending_approval_count = ?2, pending_user_input_count = ?3, updated_at = ?4 \
         WHERE thread_id = ?1",
        params![thread_id, approvals, user_inputs, updated_at],
    )
    .map_err(|e| err(format!("pending interaction shell counts: {e}")))?;
    Ok(())
}

#[derive(Debug, Clone)]
struct PendingInteractionRow {
    interaction_kind: String,
    request_id: String,
    thread_id: String,
    turn_id: Option<String>,
    lifecycle_generation: Option<String>,
    status: String,
    decision: Option<String>,
    response_command_id: Option<String>,
    response_requested_at: Option<String>,
    created_at: String,
    resolved_at: Option<String>,
}

fn load_pending_interaction_row(
    conn: &Connection,
    thread_id: &str,
    interaction_kind: &str,
    request_id: &str,
) -> rusqlite::Result<Option<PendingInteractionRow>> {
    conn.query_row(
        "SELECT interaction_kind, request_id, thread_id, turn_id, lifecycle_generation, \
                status, decision, response_command_id, response_requested_at, created_at, resolved_at \
         FROM projection_pending_interactions \
         WHERE thread_id = ?1 AND interaction_kind = ?2 AND request_id = ?3",
        params![thread_id, interaction_kind, request_id],
        |row| {
            Ok(PendingInteractionRow {
                interaction_kind: row.get(0)?,
                request_id: row.get(1)?,
                thread_id: row.get(2)?,
                turn_id: row.get(3)?,
                lifecycle_generation: row.get(4)?,
                status: row.get(5)?,
                decision: row.get(6)?,
                response_command_id: row.get(7)?,
                response_requested_at: row.get(8)?,
                created_at: row.get(9)?,
                resolved_at: row.get(10)?,
            })
        },
    )
    .optional()
}

fn upsert_pending_interaction_row(
    conn: &Connection,
    row: &PendingInteractionRow,
) -> Result<(), WsErr> {
    conn.execute(
        "INSERT INTO projection_pending_interactions \
         (interaction_kind, request_id, thread_id, turn_id, lifecycle_generation, status, \
          decision, response_command_id, response_requested_at, created_at, resolved_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) \
         ON CONFLICT(thread_id, interaction_kind, request_id) DO UPDATE SET \
          turn_id = excluded.turn_id, \
          lifecycle_generation = excluded.lifecycle_generation, \
          status = excluded.status, \
          decision = excluded.decision, \
          response_command_id = excluded.response_command_id, \
          response_requested_at = excluded.response_requested_at, \
          created_at = excluded.created_at, \
          resolved_at = excluded.resolved_at",
        params![
            row.interaction_kind,
            row.request_id,
            row.thread_id,
            row.turn_id,
            row.lifecycle_generation,
            row.status,
            row.decision,
            row.response_command_id,
            row.response_requested_at,
            row.created_at,
            row.resolved_at,
        ],
    )
    .map_err(|e| err(format!("pending interaction projection: {e}")))?;
    Ok(())
}

fn pending_interaction_kind_for_activity(kind: &str) -> Option<&'static str> {
    match kind {
        "approval.requested" | "approval.resolved" | "provider.approval.respond.failed" => {
            Some("approval")
        }
        "user-input.requested" | "user-input.resolved" | "provider.user-input.respond.failed" => {
            Some("userInput")
        }
        _ => None,
    }
}

#[derive(Debug, Clone)]
struct PendingFailureMarker {
    interaction_kind: &'static str,
    request_id: String,
    lifecycle_generation: Option<String>,
    stale_at: String,
}

fn pending_failure_marker_from_parts(
    kind: &str,
    payload: &Value,
    created_at: &str,
) -> Option<PendingFailureMarker> {
    let interaction_kind = match kind {
        "provider.approval.respond.failed" => "approval",
        "provider.user-input.respond.failed" => "userInput",
        _ => return None,
    };
    let object = payload.as_object()?;
    let request_id = object
        .get("requestId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())?
        .to_string();
    let detail = object.get("detail").and_then(Value::as_str).unwrap_or("");
    if !is_stale_pending_request_detail(detail) {
        return None;
    }
    let lifecycle_generation = object
        .get("lifecycleGeneration")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    Some(PendingFailureMarker {
        interaction_kind,
        request_id,
        lifecycle_generation,
        stale_at: created_at.to_string(),
    })
}

fn pending_failure_marker_from_activity(activity: &Value) -> Option<PendingFailureMarker> {
    let kind = activity.get("kind").and_then(Value::as_str)?;
    let created_at = activity
        .get("createdAt")
        .and_then(Value::as_str)
        .unwrap_or("");
    let payload = activity.get("payload")?;
    pending_failure_marker_from_parts(kind, payload, created_at)
}

fn pending_failure_markers_for_thread(
    conn: &Connection,
    thread_id: &str,
) -> Vec<PendingFailureMarker> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT kind, payload_json, created_at FROM projection_thread_activities \
         WHERE thread_id = ?1 \
           AND kind IN ('provider.approval.respond.failed', 'provider.user-input.respond.failed')",
    ) else {
        return Vec::new();
    };
    let Ok(mut rows) = stmt.query(params![thread_id]) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    while let Ok(Some(row)) = rows.next() {
        let Ok(kind) = row.get::<_, String>(0) else {
            continue;
        };
        let Ok(payload_json) = row.get::<_, String>(1) else {
            continue;
        };
        let Ok(created_at) = row.get::<_, String>(2) else {
            continue;
        };
        let Ok(payload) = serde_json::from_str::<Value>(&payload_json) else {
            continue;
        };
        if let Some(marker) = pending_failure_marker_from_parts(&kind, &payload, &created_at) {
            out.push(marker);
        }
    }
    out
}

fn pending_interaction_marked_stale(
    markers: &[PendingFailureMarker],
    interaction_kind: &str,
    request_id: &str,
    lifecycle_generation: Option<&str>,
    created_at: &str,
) -> bool {
    let mut legacy_stale_at: Option<&str> = None;
    for marker in markers {
        if marker.interaction_kind != interaction_kind || marker.request_id != request_id {
            continue;
        }
        match marker.lifecycle_generation.as_deref() {
            Some(generation) => {
                if lifecycle_generation == Some(generation) {
                    return true;
                }
            }
            None => {
                if legacy_stale_at.is_none_or(|current| marker.stale_at.as_str() > current) {
                    legacy_stale_at = Some(marker.stale_at.as_str());
                }
            }
        }
    }
    legacy_stale_at.is_some_and(|stale_at| stale_at >= created_at)
}

fn pending_interaction_activity_marks_stale(activity: &Value, row: &PendingInteractionRow) -> bool {
    let Some(marker) = pending_failure_marker_from_activity(activity) else {
        return false;
    };
    if marker.interaction_kind != row.interaction_kind || marker.request_id != row.request_id {
        return false;
    }
    pending_interaction_marked_stale(
        &[marker],
        &row.interaction_kind,
        &row.request_id,
        row.lifecycle_generation.as_deref(),
        &row.created_at,
    )
}

fn stale_pending_request_detail(interaction_kind: &str, request_id: &str) -> String {
    let request_kind = if interaction_kind == "approval" {
        "approval"
    } else {
        "user-input"
    };
    format!(
        "Stale pending {request_kind} request: {request_id}. \
         Provider callback state does not survive app restarts or recovered sessions. \
         Restart the turn to continue."
    )
}

fn responding_interaction_reclaim_cutoff(requested_at: &str) -> String {
    match iso_ms(requested_at) {
        Some(ms) => iso_from_ms(ms - 30_000),
        None => requested_at.to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PendingResponseClaimOutcome {
    Claimed,
    Duplicate,
    Unclaimable {
        detail: String,
        settlement_status: &'static str,
    },
}

pub(super) fn claim_pending_interaction_response(
    conn: &Connection,
    thread_id: &str,
    interaction_kind: &str,
    request_id: &str,
    lifecycle_generation: Option<&str>,
    response_command_id: &str,
    decision: Option<&str>,
    requested_at: &str,
    occurred_at: &str,
) -> Result<PendingResponseClaimOutcome, WsErr> {
    let existing = load_pending_interaction_row(conn, thread_id, interaction_kind, request_id)
        .map_err(|e| err(format!("load pending interaction: {e}")))?;
    let Some(existing) = existing else {
        return Ok(PendingResponseClaimOutcome::Unclaimable {
            detail: stale_pending_request_detail(interaction_kind, request_id),
            settlement_status: "uncertain",
        });
    };
    let missing_generation_detail =
        "Refresh this thread before answering: the provider lifecycle generation is missing.";
    if existing.status == "confirmed" {
        return Ok(PendingResponseClaimOutcome::Duplicate);
    }
    let markers = pending_failure_markers_for_thread(conn, thread_id);
    let is_stale = pending_interaction_marked_stale(
        &markers,
        interaction_kind,
        request_id,
        existing.lifecycle_generation.as_deref(),
        &existing.created_at,
    );
    let generation_matches = match (
        lifecycle_generation,
        existing.lifecycle_generation.as_deref(),
    ) {
        (None, None) => true,
        (Some(command), Some(row)) => command == row,
        _ => false,
    };
    let reclaimable = existing
        .response_requested_at
        .as_deref()
        .is_none_or(|response_at| {
            response_at <= responding_interaction_reclaim_cutoff(requested_at).as_str()
        });
    let claim_allowed = !is_stale
        && generation_matches
        && (matches!(
            existing.status.as_str(),
            "pending" | "retryable" | "uncertain"
        ) || (existing.status == "responding" && reclaimable));
    if !claim_allowed {
        if existing.status == "responding" || existing.status == "confirmed" {
            return Ok(PendingResponseClaimOutcome::Duplicate);
        }
        if existing.lifecycle_generation.is_some() && lifecycle_generation.is_none() {
            return Ok(PendingResponseClaimOutcome::Unclaimable {
                detail: missing_generation_detail.to_string(),
                settlement_status: "retryable",
            });
        }
        return Ok(PendingResponseClaimOutcome::Unclaimable {
            detail: stale_pending_request_detail(interaction_kind, request_id),
            settlement_status: "uncertain",
        });
    }
    let cutoff = responding_interaction_reclaim_cutoff(requested_at);
    let updated = conn
        .execute(
            "UPDATE projection_pending_interactions \
             SET status = 'responding', decision = ?4, response_command_id = ?5, \
                 response_requested_at = ?6, resolved_at = NULL \
             WHERE thread_id = ?1 AND interaction_kind = ?2 AND request_id = ?3 \
               AND status <> 'confirmed' \
               AND ( \
                 status IN ('pending', 'retryable', 'uncertain') \
                 OR (status = 'responding' \
                   AND (response_requested_at IS NULL OR response_requested_at <= ?7)) \
               ) \
               AND ( \
                 (?8 IS NULL AND lifecycle_generation IS NULL) \
                 OR lifecycle_generation = ?8 \
               )",
            params![
                thread_id,
                interaction_kind,
                request_id,
                decision,
                response_command_id,
                requested_at,
                cutoff,
                lifecycle_generation,
            ],
        )
        .map_err(|e| err(format!("claim pending interaction: {e}")))?;
    if updated == 0 {
        return Ok(PendingResponseClaimOutcome::Duplicate);
    }
    refresh_pending_interaction_shell_counts(conn, thread_id, occurred_at)?;
    Ok(PendingResponseClaimOutcome::Claimed)
}

pub(super) fn settle_pending_interaction_from_activity(
    conn: &Connection,
    thread_id: &str,
    activity: &Value,
) -> Result<(), WsErr> {
    let Some(kind) = activity.get("kind").and_then(Value::as_str) else {
        return Ok(());
    };
    let Some(interaction_kind) = pending_interaction_kind_for_activity(kind) else {
        return Ok(());
    };
    let Some(payload) = activity.get("payload").and_then(Value::as_object) else {
        return Ok(());
    };
    let Some(request_id) = payload
        .get("requestId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return Ok(());
    };
    let activity_created_at = activity
        .get("createdAt")
        .and_then(Value::as_str)
        .unwrap_or("");
    let lifecycle_generation = payload
        .get("lifecycleGeneration")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let existing = load_pending_interaction_row(conn, thread_id, interaction_kind, request_id)
        .map_err(|e| err(format!("load pending interaction: {e}")))?;
    let next_row: PendingInteractionRow;
    if kind == "approval.resolved" || kind == "user-input.resolved" {
        if let Some(generation) = lifecycle_generation.as_deref()
            && let Some(existing) = existing.as_ref()
            && existing.lifecycle_generation.as_deref() != Some(generation)
        {
            return Ok(());
        }
        let decision = if kind == "approval.resolved" {
            payload
                .get("decision")
                .and_then(Value::as_str)
                .filter(|value| {
                    matches!(*value, "accept" | "acceptForSession" | "decline" | "cancel")
                })
                .map(str::to_string)
        } else {
            None
        };
        next_row = PendingInteractionRow {
            interaction_kind: interaction_kind.to_string(),
            request_id: request_id.to_string(),
            thread_id: thread_id.to_string(),
            turn_id: existing
                .as_ref()
                .and_then(|row| row.turn_id.clone())
                .or_else(|| {
                    activity
                        .get("turnId")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                }),
            lifecycle_generation: existing
                .as_ref()
                .map(|row| row.lifecycle_generation.clone())
                .unwrap_or_else(|| lifecycle_generation.clone()),
            status: "confirmed".to_string(),
            decision,
            response_command_id: existing
                .as_ref()
                .and_then(|row| row.response_command_id.clone()),
            response_requested_at: existing
                .as_ref()
                .and_then(|row| row.response_requested_at.clone()),
            created_at: existing
                .as_ref()
                .map(|row| row.created_at.clone())
                .unwrap_or_else(|| activity_created_at.to_string()),
            resolved_at: Some(activity_created_at.to_string()),
        };
    } else if kind == "provider.approval.respond.failed"
        || kind == "provider.user-input.respond.failed"
    {
        let Some(existing_row) = existing.as_ref() else {
            return Ok(());
        };
        let response_command_id = payload
            .get("responseCommandId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty());
        if let Some(response_command_id) = response_command_id {
            if existing_row.status != "responding" {
                return Ok(());
            }
            if let Some(generation) = lifecycle_generation.as_deref()
                && existing_row.lifecycle_generation.as_deref() != Some(generation)
            {
                return Ok(());
            }
            if existing_row.response_command_id.as_deref() != Some(response_command_id) {
                return Ok(());
            }
            let is_stale = pending_interaction_activity_marks_stale(activity, existing_row);
            let next_status = if is_stale {
                "confirmed".to_string()
            } else {
                match payload.get("settlementStatus").and_then(Value::as_str) {
                    Some("retryable") => "retryable".to_string(),
                    _ => "uncertain".to_string(),
                }
            };
            let resolved_at = if is_stale {
                Some(activity_created_at.to_string())
            } else {
                None
            };
            next_row = PendingInteractionRow {
                status: next_status,
                resolved_at,
                ..existing_row.clone()
            };
        } else {
            if existing_row.status == "confirmed" {
                return Ok(());
            }
            if !pending_interaction_activity_marks_stale(activity, existing_row) {
                return Ok(());
            }
            next_row = PendingInteractionRow {
                status: "confirmed".to_string(),
                resolved_at: Some(activity_created_at.to_string()),
                ..existing_row.clone()
            };
        }
    } else {
        if let Some(row) = existing.as_ref()
            && matches!(
                row.status.as_str(),
                "responding" | "confirmed" | "uncertain"
            )
            && row.lifecycle_generation == lifecycle_generation
        {
            return Ok(());
        }
        let created_at = existing
            .as_ref()
            .filter(|row| row.lifecycle_generation == lifecycle_generation)
            .map(|row| row.created_at.clone())
            .unwrap_or_else(|| activity_created_at.to_string());
        next_row = PendingInteractionRow {
            interaction_kind: interaction_kind.to_string(),
            request_id: request_id.to_string(),
            thread_id: thread_id.to_string(),
            turn_id: activity
                .get("turnId")
                .and_then(Value::as_str)
                .map(str::to_string),
            lifecycle_generation: lifecycle_generation.clone(),
            status: "pending".to_string(),
            decision: None,
            response_command_id: None,
            response_requested_at: None,
            created_at,
            resolved_at: None,
        };
    }
    upsert_pending_interaction_row(conn, &next_row)?;
    refresh_pending_interaction_shell_counts(conn, thread_id, activity_created_at)?;
    Ok(())
}

pub(crate) fn project_pending_interaction_activity(
    conn: &Connection,
    thread_id: &str,
    activity: &Value,
) -> Result<(), WsErr> {
    settle_pending_interaction_from_activity(conn, thread_id, activity)
}

pub(crate) fn journal_pending_interaction_response_failure(
    conn: &Connection,
    thread_id: &str,
    interaction_kind: &str,
    request_id: &str,
    response_command_id: Option<&str>,
    detail: &str,
    settlement_status: Option<&str>,
    lifecycle_generation: Option<&str>,
    created_at: &str,
) -> Result<(), WsErr> {
    let (kind, summary) = if interaction_kind == "approval" {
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
    if let Some(command_id) = response_command_id.filter(|value| !value.is_empty()) {
        payload.insert("responseCommandId".into(), json!(command_id));
    }
    if let Some(status) =
        settlement_status.filter(|value| matches!(*value, "retryable" | "uncertain"))
    {
        payload.insert("settlementStatus".into(), json!(status));
    }
    if let Some(generation) = lifecycle_generation.filter(|value| !value.is_empty()) {
        payload.insert("lifecycleGeneration".into(), json!(generation));
    }
    let activity = json!({
        "id": uuid_v4(),
        "tone": "error",
        "kind": kind,
        "summary": summary,
        "payload": Value::Object(payload),
        "turnId": null,
        "createdAt": created_at,
    });
    let mut command = Map::new();
    command.insert(
        "commandId".into(),
        json!(format!("provider-failure-activity:{}", uuid_v4())),
    );
    command.insert("type".into(), json!("thread.activity.append"));
    command.insert("threadId".into(), json!(thread_id));
    command.insert("createdAt".into(), json!(created_at));
    let mut ev = out_event(
        "thread.activity-appended",
        thread_id,
        created_at,
        json!({"threadId": thread_id, "activity": activity}),
    );
    ev.metadata = Some(json!({ "requestId": request_id }));
    let seq = commit_events(conn, &[ev], &command)?;
    append_activity_projection(conn, thread_id, &activity, seq)?;
    update_projection(conn, thread_id, &[("updated_at", json!(created_at))])?;
    Ok(())
}

fn journal_claimed_interaction_response_failure_with_conn(
    conn: &Connection,
    thread_id: &str,
    interaction_kind: &str,
    request_id: &str,
    detail: &str,
    settlement_status: &str,
    created_at: &str,
) -> Result<(), WsErr> {
    let claimed: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT response_command_id, lifecycle_generation \
             FROM projection_pending_interactions \
             WHERE thread_id = ?1 AND request_id = ?2 AND interaction_kind = ?3 \
               AND status = 'responding'",
            params![thread_id, request_id, interaction_kind],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| err(e.to_string()))?;
    let Some((Some(command_id), lifecycle_generation)) = claimed else {
        return Ok(());
    };
    if command_id.is_empty() {
        return Ok(());
    }
    journal_pending_interaction_response_failure(
        conn,
        thread_id,
        interaction_kind,
        request_id,
        Some(&command_id),
        detail,
        Some(settlement_status),
        lifecycle_generation.as_deref(),
        created_at,
    )
}

pub(crate) fn journal_claimed_interaction_response_failure(
    thread_id: &str,
    interaction_kind: &str,
    request_id: &str,
    detail: &str,
    settlement_status: &str,
) -> Result<(), WsErr> {
    let conn = open_state_rw()?;
    journal_claimed_interaction_response_failure_with_conn(
        &conn,
        thread_id,
        interaction_kind,
        request_id,
        detail,
        settlement_status,
        &iso_now_ms(),
    )
}

#[cfg(test)]
fn write_claimed_interaction_response_with_conn<F>(
    conn: &Connection,
    thread_id: &str,
    interaction_kind: &str,
    request_id: &str,
    settlement_status: &str,
    write: F,
) -> Result<(), WsErr>
where
    F: FnOnce() -> Result<(), WsErr>,
{
    match write() {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = journal_claimed_interaction_response_failure_with_conn(
                conn,
                thread_id,
                interaction_kind,
                request_id,
                &error.0,
                settlement_status,
                &iso_now_ms(),
            );
            Err(error)
        }
    }
}

pub(crate) fn write_claimed_interaction_response<F>(
    thread_id: &str,
    interaction_kind: &str,
    request_id: &str,
    settlement_status: &str,
    write: F,
) -> Result<(), WsErr>
where
    F: FnOnce() -> Result<(), WsErr>,
{
    match write() {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = journal_claimed_interaction_response_failure(
                thread_id,
                interaction_kind,
                request_id,
                &error.0,
                settlement_status,
            );
            Err(error)
        }
    }
}

fn other_turn_still_open(conn: &Connection, thread_id: &str, turn_id: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM projection_turns \
         WHERE thread_id = ?1 AND turn_id IS NOT NULL AND turn_id <> '' \
           AND turn_id <> ?2 AND completed_at IS NULL",
        params![thread_id, turn_id],
        |r| r.get::<_, i64>(0),
    )
    .map(|count| count > 0)
    .unwrap_or(true)
}

/// Upstream terminal-turn settlement (`ProviderRuntimeIngestion`): an approval
/// or user-input callback dies with the turn that owns it, so any row the ended
/// turn still expects an answer for can never be answered. Settle those rows
/// (and orphaned turn-less rows once the thread has no other live turn) through
/// the shared stale-request failure activity so the card and pending counts
/// clear. Claude is excluded because its background callbacks can outlive a
/// foreground turn.
pub(super) fn settle_pending_interactions_for_ended_turn(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
    now: &str,
) {
    let provider: Option<String> = conn
        .query_row(
            "SELECT provider_name FROM projection_thread_sessions WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten();
    if provider.as_deref() == Some("claudeAgent") {
        return;
    }
    let include_turnless = !other_turn_still_open(conn, thread_id, turn_id);
    let mut rows: Vec<(String, String, Option<String>)> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT interaction_kind, request_id, lifecycle_generation \
         FROM projection_pending_interactions \
         WHERE thread_id = ?1 AND status <> 'confirmed' \
           AND (turn_id = ?2 OR (?3 = 1 AND (turn_id IS NULL OR turn_id = ''))) \
         ORDER BY created_at ASC, interaction_kind ASC, request_id ASC",
    ) {
        if let Ok(mapped) = stmt.query_map(params![thread_id, turn_id, include_turnless], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        }) {
            rows = mapped.filter_map(Result::ok).collect();
        }
    }
    for (interaction_kind, request_id, lifecycle_generation) in rows {
        let command = plan_stale_pending_request_activity_command(
            &format!("provider-turn-end:{turn_id}"),
            thread_id,
            &interaction_kind,
            &request_id,
            lifecycle_generation.as_deref(),
            now,
        );
        let _ = thread_activity_append_on(conn, &command);
    }
}

fn settle_unanswerable_pending_interactions(
    conn: &Connection,
    thread_id: &str,
    command_prefix: &str,
    lifecycle_generation_scope: Option<&str>,
    now: &str,
) {
    let mut rows: Vec<(String, String, Option<String>)> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT interaction_kind, request_id, lifecycle_generation \
         FROM projection_pending_interactions \
         WHERE thread_id = ?1 AND status <> 'confirmed' \
           AND (?2 IS NULL OR lifecycle_generation = ?2) \
         ORDER BY created_at ASC, interaction_kind ASC, request_id ASC",
    ) {
        if let Ok(mapped) = stmt.query_map(params![thread_id, lifecycle_generation_scope], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        }) {
            rows = mapped.filter_map(Result::ok).collect();
        }
    }
    for (interaction_kind, request_id, lifecycle_generation) in rows {
        let command = plan_stale_pending_request_activity_command(
            command_prefix,
            thread_id,
            &interaction_kind,
            &request_id,
            lifecycle_generation.as_deref(),
            now,
        );
        let _ = thread_activity_append_on(conn, &command);
    }
}

/// Lifecycle generation of the thread's current provider session, stored in
/// the durable provider session runtime row.
pub(crate) fn current_provider_lifecycle_generation(
    conn: &Connection,
    thread_id: &str,
) -> Option<String> {
    conn.query_row(
        "SELECT lifecycle_generation FROM provider_session_runtime WHERE thread_id = ?1",
        params![thread_id],
        |r| r.get::<_, Option<String>>(0),
    )
    .ok()
    .flatten()
    .filter(|generation| !generation.is_empty())
}

/// Upstream `session.started` boundary: a freshly (re)started provider runtime
/// has empty in-memory approval/user-input callbacks, so every unsettled row
/// recorded before this boundary can never be answered. Rotate the thread's
/// lifecycle generation and settle those rows through the shared stale-request
/// failure activity. A reused parked process is not a new session and must not
/// call this.
pub(crate) fn provider_session_started(
    conn: &Connection,
    thread_id: &str,
    provider: &str,
    runtime_mode: &str,
    now: &str,
) -> Result<String, WsErr> {
    let generation = uuid_v4();
    conn.execute(
        "INSERT INTO provider_session_runtime \
         (thread_id, provider_name, adapter_key, runtime_mode, status, \
          lifecycle_generation, last_seen_at) \
         VALUES (?1, ?2, ?2, ?3, 'stopped', ?4, ?5) \
         ON CONFLICT(thread_id) DO UPDATE SET \
          provider_name = excluded.provider_name, \
          adapter_key = excluded.adapter_key, \
          runtime_mode = excluded.runtime_mode, \
          lifecycle_generation = excluded.lifecycle_generation, \
          last_seen_at = excluded.last_seen_at",
        params![thread_id, provider, runtime_mode, generation, now],
    )
    .map_err(|e| err(format!("provider session start: {e}")))?;
    settle_unanswerable_pending_interactions(
        conn,
        thread_id,
        &format!("provider-session-start:{generation}"),
        None,
        now,
    );
    Ok(generation)
}

/// Upstream `session.exited` boundary: the runtime owning a lifecycle
/// generation is gone, so every turn in that generation dies with it. Settle
/// the unsettled interactions opened in the exited generation without touching
/// other generations. Without a generation on the event, fall back to settling
/// every unsettled row (the same blanket scope `session.started` uses).
pub(crate) fn provider_session_exited(
    conn: &Connection,
    thread_id: &str,
    lifecycle_generation: Option<&str>,
    now: &str,
) {
    settle_unanswerable_pending_interactions(
        conn,
        thread_id,
        &format!(
            "provider-session-exit:{}",
            lifecycle_generation.unwrap_or("all")
        ),
        lifecycle_generation,
        now,
    );
    let _ = conn.execute(
        "UPDATE provider_session_runtime \
         SET status = 'stopped', last_seen_at = ?2 \
         WHERE thread_id = ?1 AND (?3 IS NULL OR lifecycle_generation = ?3)",
        params![thread_id, now, lifecycle_generation],
    );
}

#[cfg(test)]
mod pending_interaction_settlement_tests;
