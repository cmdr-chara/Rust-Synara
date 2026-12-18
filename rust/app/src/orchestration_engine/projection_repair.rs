use super::{
    Connection, Value, WsErr, append_activity_projection, apply_conversation_rollback_projection,
    claim_pending_interaction_response, err, iso_now_ms, json, json_to_sql, open_state_rw, params,
    payload_after_persisted_upcast, project_message_sent, project_thread_created,
    update_projection, write_proposed_plan_projection,
};

// ---- orchestration.repairState ----
//
// Rebuilds the derived projection state from the event log, matching upstream
// runProjectionRepair: replay saved events to a durable fence and return
// the refreshed read model. SQLite keeps a consistent view for other readers.

const REPAIR_METADATA_PROJECTORS: &[&str] = &[
    "projection.hot",
    "projection.projects",
    "projection.threads",
    "projection.thread-messages",
    "projection.thread-proposed-plans",
    "projection.thread-activities",
    "projection.thread-sessions",
    "projection.checkpoints",
];

const REPAIR_REQUIRED_PROJECTORS: &[&str] = &[
    "projection.hot",
    "projection.projects",
    "projection.threads",
    "projection.thread-shell-summaries",
    "projection.thread-messages",
    "projection.thread-proposed-plans",
    "projection.thread-activities",
    "projection.thread-sessions",
    "projection.thread-turns",
    "projection.checkpoints",
    "projection.pending-approvals",
];

/// thread.meta-updated payload key -> projection_threads column.
const META_PATCH_COLS: &[(&str, &str)] = &[
    ("title", "title"),
    ("parentThreadId", "parent_thread_id"),
    ("subagentAgentId", "subagent_agent_id"),
    ("subagentNickname", "subagent_nickname"),
    ("subagentRole", "subagent_role"),
    ("notes", "notes"),
    ("isPinned", "is_pinned"),
    ("settledAt", "settled_at"),
    ("snoozedUntil", "snoozed_until"),
    ("snoozeReminderAt", "snooze_reminder_at"),
    ("envMode", "env_mode"),
    ("branch", "branch"),
    ("worktreePath", "worktree_path"),
    ("workingDirectory", "working_directory"),
    ("associatedWorktreePath", "associated_worktree_path"),
    ("associatedWorktreeBranch", "associated_worktree_branch"),
    ("associatedWorktreeRef", "associated_worktree_ref"),
    ("goal", "goal"),
    ("goalStartedAt", "goal_started_at"),
    ("goalPausedAt", "goal_paused_at"),
    (
        "usageLimitRecoveryCancelledAt",
        "usage_limit_recovery_cancelled_at",
    ),
    (
        "usageLimitRecoveryCancelledTurnId",
        "usage_limit_recovery_cancelled_turn_id",
    ),
    (
        "usageLimitRecoveryLastResetAt",
        "usage_limit_recovery_last_reset_at",
    ),
    ("updatedAt", "updated_at"),
];

/// thread.meta-updated payload keys stored as JSON text columns.
const META_JSON_COLS: &[(&str, &str)] = &[
    ("modelSelection", "model_selection_json"),
    ("handoff", "handoff_json"),
    ("pinnedMessages", "pinned_messages_json"),
    ("pullRequests", "pull_requests_json"),
    ("lastKnownPr", "last_known_pr_json"),
    ("goalAchievements", "goal_achievements_json"),
    ("usageLimitRecovery", "usage_limit_recovery_json"),
    (
        "usageLimitRecoverySource",
        "usage_limit_recovery_source_json",
    ),
];

pub(super) fn replay_session_projection(
    conn: &Connection,
    thread_id: &str,
    session: &Value,
    occurred_at: &str,
) -> Result<(), WsErr> {
    let g = |k: &str| json_to_sql(&session.get(k).cloned().unwrap_or(Value::Null));
    conn.execute(
        "INSERT INTO projection_thread_sessions \
         (thread_id, status, provider_name, provider_session_id, provider_thread_id, \
          active_turn_id, last_error, updated_at, runtime_mode, provider_instance_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
         ON CONFLICT(thread_id) DO UPDATE SET \
          status=excluded.status, provider_name=excluded.provider_name, \
          provider_session_id=excluded.provider_session_id, \
          provider_thread_id=excluded.provider_thread_id, \
          active_turn_id=excluded.active_turn_id, last_error=excluded.last_error, \
          updated_at=excluded.updated_at, runtime_mode=excluded.runtime_mode, \
          provider_instance_id=excluded.provider_instance_id",
        params![
            thread_id,
            g("status"),
            g("providerName"),
            g("providerSessionId"),
            g("providerThreadId"),
            g("activeTurnId"),
            g("lastError"),
            g("updatedAt"),
            g("runtimeMode"),
            g("providerInstanceId"),
        ],
    )
    .map_err(|e| err(format!("session projection: {e}")))?;
    settle_open_turn_from_session(conn, thread_id, session, occurred_at)?;
    conn.execute(
        "UPDATE projection_threads SET updated_at = CASE \
           WHEN updated_at IS NULL OR updated_at < ?2 THEN ?2 ELSE updated_at END \
         WHERE thread_id = ?1",
        params![thread_id, occurred_at],
    )
    .map_err(|e| err(format!("session thread updated_at projection: {e}")))?;
    Ok(())
}

/// Mirrors `settleTurnStateFromSession` + the `thread.session-set` turn
/// finalization: terminal session updates close the newest still-open bound
/// turn (preferring the session's active turn id when present). Unbound queued
/// turn starts stay intact so pending queued work is preserved.
fn settle_open_turn_from_session(
    conn: &Connection,
    thread_id: &str,
    session: &Value,
    occurred_at: &str,
) -> Result<(), WsErr> {
    let status = session.get("status").and_then(Value::as_str).unwrap_or("");
    let active_turn_id = session
        .get("activeTurnId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    if active_turn_id.is_some() && status != "error" {
        return Ok(());
    }
    if !matches!(status, "error" | "interrupted" | "stopped" | "ready") {
        return Ok(());
    }
    let open_turns: Vec<(String, String)> = conn
        .prepare(
            "SELECT turn_id, COALESCE(state, '') FROM projection_turns \
             WHERE thread_id = ?1 AND turn_id IS NOT NULL AND turn_id <> '' \
               AND completed_at IS NULL \
             ORDER BY requested_at DESC, turn_id DESC",
        )
        .and_then(|mut stmt| {
            let rows = stmt
                .query_map(params![thread_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .filter_map(Result::ok)
                .collect::<Vec<_>>();
            Ok(rows)
        })
        .unwrap_or_default();
    let selected = active_turn_id
        .and_then(|active| open_turns.iter().find(|(turn_id, _)| turn_id == active))
        .or_else(|| open_turns.first());
    let Some((turn_id, existing_state)) = selected else {
        return Ok(());
    };
    let next_state = match status {
        "error" => "error",
        "interrupted" | "stopped" => "interrupted",
        "ready" => match existing_state.as_str() {
            "error" => "error",
            "interrupted" => "interrupted",
            _ => "completed",
        },
        _ => return Ok(()),
    };
    let completed_at = session
        .get("updatedAt")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(occurred_at);
    conn.execute(
        "UPDATE projection_turns \
         SET state = ?3, completed_at = ?4, \
             started_at = COALESCE(started_at, ?4), \
             requested_at = CASE WHEN requested_at IS NULL OR requested_at = '' \
               THEN ?4 ELSE requested_at END \
         WHERE thread_id = ?1 AND turn_id = ?2",
        params![thread_id, turn_id, next_state, completed_at],
    )
    .map_err(|e| err(format!("session turn settlement: {e}")))?;
    Ok(())
}

fn replay_pinned_projection(
    conn: &Connection,
    event_type: &str,
    thread_id: &str,
    p: &Value,
    updated_at: &str,
) -> Result<(), WsErr> {
    let pins_json: Option<String> = conn
        .query_row(
            "SELECT pinned_messages_json FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .unwrap_or(None);
    let mut pins: Vec<Value> = pins_json
        .as_deref()
        .and_then(|j| serde_json::from_str(j).ok())
        .unwrap_or_default();
    match event_type {
        "thread.pinned-message-added" => {
            if let Some(pin) = p.get("pin") {
                let mid = pin.get("messageId").and_then(Value::as_str).unwrap_or("");
                if !pins
                    .iter()
                    .any(|x| x.get("messageId").and_then(Value::as_str) == Some(mid))
                {
                    pins.push(pin.clone());
                }
            }
        }
        "thread.pinned-message-removed" => {
            let mid = p.get("messageId").and_then(Value::as_str).unwrap_or("");
            pins.retain(|x| x.get("messageId").and_then(Value::as_str) != Some(mid));
        }
        "thread.pinned-message-done-set" | "thread.pinned-message-label-set" => {
            let mid = p.get("messageId").and_then(Value::as_str).unwrap_or("");
            if let Some(pin) = pins
                .iter_mut()
                .find(|x| x.get("messageId").and_then(Value::as_str) == Some(mid))
            {
                if event_type == "thread.pinned-message-done-set" {
                    pin["done"] = p.get("done").cloned().unwrap_or(Value::Null);
                } else {
                    pin["label"] = p.get("label").cloned().unwrap_or(Value::Null);
                }
            }
        }
        _ => {}
    }
    update_projection(
        conn,
        thread_id,
        &[
            (
                "pinned_messages_json",
                json!(Value::Array(pins).to_string()),
            ),
            ("updated_at", json!(updated_at)),
        ],
    )
}

/// Re-apply one stored event's projection writes. Mirrors exactly what the
/// dispatch-time writers emit so a replay rebuilds the same read model.
pub(super) fn replay_projection_event(
    conn: &Connection,
    event_type: &str,
    stream_id: &str,
    payload: &Value,
    sequence: i64,
    occurred_at: &str,
) -> Result<(), WsErr> {
    replay_projection_event_with_command(
        conn,
        event_type,
        stream_id,
        payload,
        sequence,
        occurred_at,
        None,
    )
}

pub(super) fn replay_projection_event_with_command(
    conn: &Connection,
    event_type: &str,
    stream_id: &str,
    payload: &Value,
    sequence: i64,
    occurred_at: &str,
    command_id: Option<&str>,
) -> Result<(), WsErr> {
    let pg = |k: &str| payload.get(k).cloned().unwrap_or(Value::Null);
    let ps = |k: &str| payload.get(k).and_then(Value::as_str).unwrap_or("");
    match event_type {
        "space.created" => {
            conn.execute(
                "INSERT OR REPLACE INTO projection_spaces \
                 (space_id, name, icon, sort_order, created_at, updated_at, deleted_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)",
                params![
                    ps("spaceId"),
                    ps("name"),
                    ps("icon"),
                    payload
                        .get("sortOrder")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    json_to_sql(&pg("createdAt")),
                    json_to_sql(&pg("updatedAt")),
                ],
            )
            .map_err(|e| err(format!("space projection: {e}")))?;
        }
        "space.meta-updated" => {
            let mut sets: Vec<(&str, Value)> = Vec::new();
            for (k, col) in [
                ("name", "name"),
                ("icon", "icon"),
                ("updatedAt", "updated_at"),
            ] {
                if let Some(v) = payload.get(k) {
                    sets.push((col, v.clone()));
                }
            }
            let assignments: Vec<String> = sets
                .iter()
                .enumerate()
                .map(|(i, (c, _))| format!("{c} = ?{}", i + 2))
                .collect();
            if !assignments.is_empty() {
                let mut params_vec: Vec<rusqlite::types::Value> =
                    vec![rusqlite::types::Value::Text(stream_id.to_string())];
                for (_, v) in &sets {
                    params_vec.push(json_to_sql(v));
                }
                conn.execute(
                    &format!(
                        "UPDATE projection_spaces SET {} WHERE space_id = ?1",
                        assignments.join(", ")
                    ),
                    rusqlite::params_from_iter(params_vec),
                )
                .map_err(|e| err(e.to_string()))?;
            }
        }
        "space.order-updated" => {
            let ordered: Vec<String> = payload
                .get("orderedSpaceIds")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            for (i, sid) in ordered.iter().enumerate() {
                conn.execute(
                    "UPDATE projection_spaces SET sort_order = ?2, updated_at = ?3 \
                     WHERE space_id = ?1 AND sort_order != ?2",
                    params![sid, i as i64, json_to_sql(&pg("updatedAt"))],
                )
                .map_err(|e| err(e.to_string()))?;
            }
        }
        "space.deleted" => {
            conn.execute(
                "UPDATE projection_spaces SET deleted_at = ?2, updated_at = ?2 WHERE space_id = ?1",
                params![stream_id, json_to_sql(&pg("deletedAt"))],
            )
            .map_err(|e| err(e.to_string()))?;
            conn.execute(
                "UPDATE projection_projects SET space_id = NULL WHERE space_id = ?1",
                params![stream_id],
            )
            .map_err(|e| err(e.to_string()))?;
        }
        "project.created" => {
            conn.execute(
                "INSERT OR REPLACE INTO projection_projects \
                 (project_id, kind, title, workspace_root, scripts_json, created_at, updated_at, \
                  deleted_at, default_model_selection_json, is_pinned, space_id, additional_folders_json) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?9, ?10, ?11)",
                params![
                    ps("projectId"),
                    if payload.get("kind").is_some() { ps("kind").to_string() } else { "project".to_string() },
                    ps("title"),
                    ps("workspaceRoot"),
                    payload.get("scripts").map(|v| v.to_string()).unwrap_or_else(|| "[]".into()),
                    json_to_sql(&pg("createdAt")),
                    json_to_sql(&pg("updatedAt")),
                    payload.get("defaultModelSelection").map(|v| v.to_string()),
                    payload.get("isPinned").and_then(Value::as_bool).unwrap_or(false) as i64,
                    json_to_sql(&pg("spaceId")),
                    payload.get("additionalFolders").map(|v| v.to_string()).unwrap_or_else(|| "[]".into()),
                ],
            )
            .map_err(|e| err(format!("project projection: {e}")))?;
        }
        "project.meta-updated" => {
            let mut sets: Vec<(&str, Value)> = Vec::new();
            for (k, col) in [
                ("kind", "kind"),
                ("title", "title"),
                ("workspaceRoot", "workspace_root"),
                ("spaceId", "space_id"),
                ("updatedAt", "updated_at"),
            ] {
                if let Some(v) = payload.get(k) {
                    sets.push((col, v.clone()));
                }
            }
            for (k, col) in [
                ("defaultModelSelection", "default_model_selection_json"),
                ("scripts", "scripts_json"),
                ("additionalFolders", "additional_folders_json"),
            ] {
                if let Some(v) = payload.get(k) {
                    sets.push((
                        col,
                        if v.is_null() {
                            Value::Null
                        } else {
                            json!(v.to_string())
                        },
                    ));
                }
            }
            if let Some(v) = payload.get("isPinned") {
                sets.push(("is_pinned", json!(v.as_bool().unwrap_or(false) as i64)));
            }
            let assignments: Vec<String> = sets
                .iter()
                .enumerate()
                .map(|(i, (c, _))| format!("{c} = ?{}", i + 2))
                .collect();
            if !assignments.is_empty() {
                let mut params_vec: Vec<rusqlite::types::Value> =
                    vec![rusqlite::types::Value::Text(stream_id.to_string())];
                for (_, v) in &sets {
                    params_vec.push(json_to_sql(v));
                }
                conn.execute(
                    &format!(
                        "UPDATE projection_projects SET {} WHERE project_id = ?1",
                        assignments.join(", ")
                    ),
                    rusqlite::params_from_iter(params_vec),
                )
                .map_err(|e| err(e.to_string()))?;
            }
        }
        "project.deleted" => {
            conn.execute(
                "UPDATE projection_projects SET deleted_at = ?2, updated_at = ?2 \
                 WHERE project_id = ?1",
                params![stream_id, json_to_sql(&pg("deletedAt"))],
            )
            .map_err(|e| err(e.to_string()))?;
        }
        "thread.created" => {
            // The repair keeps existing thread rows: replay only heals missing
            // ones, mirroring the idempotent bootstrap apply upstream.
            let exists: bool = conn
                .query_row(
                    "SELECT COUNT(*) > 0 FROM projection_threads WHERE thread_id = ?1",
                    params![stream_id],
                    |r| r.get(0),
                )
                .unwrap_or(false);
            if !exists && let Some(obj) = payload.as_object() {
                project_thread_created(conn, obj)?;
            }
        }
        "thread.deleted" => {
            update_projection(conn, stream_id, &[("deleted_at", pg("deletedAt"))])?;
            crate::attachments_http::ensure_managed_schema(conn);
            crate::attachments_http::mark_cleanup_by_thread(
                conn,
                stream_id,
                "thread-deleted",
                occurred_at,
            )
            .map_err(|e| err(format!("mark managed attachment cleanup: {e}")))?;
        }
        "thread.archived" => {
            update_projection(
                conn,
                stream_id,
                &[
                    ("archived_at", pg("archivedAt")),
                    ("updated_at", pg("updatedAt")),
                ],
            )?;
        }
        "thread.unarchived" => {
            update_projection(
                conn,
                stream_id,
                &[
                    ("archived_at", Value::Null),
                    ("updated_at", pg("updatedAt")),
                ],
            )?;
        }
        "thread.meta-updated" => {
            let mut sets: Vec<(&str, Value)> = Vec::new();
            for (k, col) in META_PATCH_COLS {
                if let Some(v) = payload.get(*k) {
                    sets.push((col, v.clone()));
                }
            }
            for (k, col) in META_JSON_COLS {
                if let Some(v) = payload.get(*k) {
                    sets.push((
                        col,
                        if v.is_null() {
                            Value::Null
                        } else {
                            json!(v.to_string())
                        },
                    ));
                }
            }
            update_projection(conn, stream_id, &sets)?;
        }
        "thread.session-stop-requested" | "thread.turn-interrupt-requested" => {
            if payload
                .get("usageLimitRecoveryCancelledAt")
                .is_some_and(|value| !value.is_null())
            {
                let mut sets: Vec<(&str, Value)> = vec![(
                    "usage_limit_recovery_cancelled_at",
                    pg("usageLimitRecoveryCancelledAt"),
                )];
                if payload.get("usageLimitRecoveryCancelledTurnId").is_some() {
                    sets.push((
                        "usage_limit_recovery_cancelled_turn_id",
                        pg("usageLimitRecoveryCancelledTurnId"),
                    ));
                }
                update_projection(conn, stream_id, &sets)?;
            } else if payload
                .get("usageLimitRecoveryCancelledTurnId")
                .is_some_and(|value| !value.is_null())
            {
                update_projection(
                    conn,
                    stream_id,
                    &[(
                        "usage_limit_recovery_cancelled_turn_id",
                        pg("usageLimitRecoveryCancelledTurnId"),
                    )],
                )?;
            }
        }
        "thread.runtime-mode-set" => {
            update_projection(
                conn,
                stream_id,
                &[
                    ("runtime_mode", pg("runtimeMode")),
                    ("updated_at", pg("updatedAt")),
                ],
            )?;
        }
        "thread.interaction-mode-set" => {
            update_projection(
                conn,
                stream_id,
                &[
                    ("interaction_mode", pg("interactionMode")),
                    ("updated_at", pg("updatedAt")),
                ],
            )?;
        }
        "thread.claude-cache-set" => {
            update_projection(
                conn,
                stream_id,
                &[
                    ("claude_cache_review_json", pg("review")),
                    ("updated_at", pg("updatedAt")),
                ],
            )?;
        }
        "thread.sidechat-activity-recorded" => {
            update_projection(
                conn,
                stream_id,
                &[
                    ("sidechat_last_activity_at", pg("lastActivityAt")),
                    ("updated_at", json!(occurred_at)),
                ],
            )?;
        }
        "thread.sidechat-expired" => {
            update_projection(
                conn,
                stream_id,
                &[
                    ("sidechat_expired_at", pg("expiredAt")),
                    ("updated_at", json!(occurred_at)),
                ],
            )?;
        }
        "thread.pinned-message-added"
        | "thread.pinned-message-removed"
        | "thread.pinned-message-done-set"
        | "thread.pinned-message-label-set" => {
            replay_pinned_projection(conn, event_type, stream_id, payload, occurred_at)?;
        }
        "thread.approval-response-requested" | "thread.user-input-response-requested" => {
            if let Some(command_id) = command_id.filter(|value| !value.is_empty()) {
                let interaction_kind = if event_type == "thread.approval-response-requested" {
                    "approval"
                } else {
                    "userInput"
                };
                let request_id = ps("requestId");
                if !request_id.is_empty() {
                    let lifecycle_generation = payload
                        .get("lifecycleGeneration")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty());
                    let decision = if event_type == "thread.approval-response-requested" {
                        payload
                            .get("decision")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    } else {
                        Some(
                            payload
                                .get("answers")
                                .cloned()
                                .unwrap_or_else(|| json!({}))
                                .to_string(),
                        )
                    };
                    let requested_at = payload
                        .get("createdAt")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .unwrap_or(occurred_at);
                    let _ = claim_pending_interaction_response(
                        conn,
                        stream_id,
                        interaction_kind,
                        request_id,
                        lifecycle_generation,
                        command_id,
                        decision.as_deref(),
                        requested_at,
                        occurred_at,
                    )?;
                }
            }
        }
        "thread.session-set" => {
            replay_session_projection(conn, stream_id, &pg("session"), occurred_at)?;
        }
        "thread.message-sent" => {
            project_message_sent(conn, stream_id, payload, sequence)?;
        }
        "thread.activity-appended" => {
            let activity = pg("activity");
            if !activity.is_null() {
                append_activity_projection(conn, stream_id, &activity, sequence)?;
            }
        }
        "thread.conversation-rolled-back" => {
            let removed_turn_ids: Vec<String> = payload
                .get("removedTurnIds")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if !ps("messageId").is_empty() {
                let prune_attachments = payload.get("numTurns").and_then(Value::as_i64) != Some(0)
                    && payload.get("skipAttachmentPrune").and_then(Value::as_bool) != Some(true);
                apply_conversation_rollback_projection(
                    conn,
                    stream_id,
                    ps("messageId"),
                    &removed_turn_ids,
                    sequence,
                    occurred_at,
                    prune_attachments,
                )?;
                if payload.get("resetContinuation").and_then(Value::as_bool) == Some(true) {
                    super::rollback::reset_continuation(conn, stream_id, ps("messageId"))?;
                }
            }
        }
        "thread.proposed-plan-upserted" => {
            write_proposed_plan_projection(conn, stream_id, &pg("proposedPlan"))?;
        }
        // Request/record events and lifecycle markers with no projection writes.
        _ => {}
    }
    Ok(())
}

pub(super) fn repair_state() -> Result<Value, WsErr> {
    let mut conn = open_state_rw()?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| err(e.to_string()))?;
    let snapshot = rebuild(&mut conn)?;
    crate::orchestration_snapshot::invalidate_repaired_shell();
    Ok(snapshot)
}

fn rebuild(db: &mut Connection) -> Result<Value, WsErr> {
    // Acquire the write lock before reading the fence. Roll back every projection,
    // including messages, pending interactions and attachment jobs, on any error.
    let conn = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| err(format!("Could not start local repair: {e}")))?;
    let repair_fence: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events",
            [],
            |r| r.get(0),
        )
        .map_err(|e| {
            err(format!(
                "Failed to capture the durable event fence before repair: {e}"
            ))
        })?;

    // Preserve imported rows for which this database has no creation event.
    // The creation projectors replace their own rows during replay.
    let metadata_list = REPAIR_METADATA_PROJECTORS
        .iter()
        .map(|p| format!("'{p}'"))
        .collect::<Vec<_>>()
        .join(",");
    conn.execute_batch(&format!("DELETE FROM projection_state WHERE projector IN ({metadata_list});"))
        .map_err(|e| err(format!("Failed to reset local projection cursors: {e}")))?;

    {
        let mut st = conn
            .prepare(
                "SELECT event_type, stream_id, payload_json, sequence, occurred_at, \
                        metadata_json, command_id \
                 FROM orchestration_events ORDER BY sequence",
            )
            .map_err(|e| err(e.to_string()))?;
        let mut rows = st.query([]).map_err(|e| err(e.to_string()))?;
        while let Some(row) = rows.next().map_err(|e| err(e.to_string()))? {
            let event_type: String = row.get(0).map_err(|e| err(e.to_string()))?;
            let stream_id: String = row.get(1).map_err(|e| err(e.to_string()))?;
            let payload_json: String = row.get(2).map_err(|e| err(e.to_string()))?;
            let sequence: i64 = row.get(3).map_err(|e| err(e.to_string()))?;
            let occurred_at: String = row.get(4).map_err(|e| err(e.to_string()))?;
            let metadata_json: String = row.get(5).map_err(|e| err(e.to_string()))?;
            let command_id: Option<String> = row.get(6).map_err(|e| err(e.to_string()))?;
            let parsed: Value = serde_json::from_str(&payload_json)
                .map_err(|_| err(format!("Invalid saved event at sequence {sequence}.")))?;
            if !parsed.is_object() {
                return Err(err(format!("Invalid saved event at sequence {sequence}.")));
            }
            let payload = payload_after_persisted_upcast(&event_type, &parsed, &metadata_json);
            replay_projection_event_with_command(
                &conn,
                &event_type,
                &stream_id,
                &payload,
                sequence,
                &occurred_at,
                command_id.as_deref(),
            )?;
        }
    }

    // Stamp every required projector cursor at the captured fence.
    let now = iso_now_ms();
    for name in REPAIR_REQUIRED_PROJECTORS {
        if let Err(e) = conn.execute(
            "INSERT OR REPLACE INTO projection_state \
             (projector, last_applied_sequence, updated_at) VALUES (?1, ?2, ?3)",
            params![name, repair_fence, now],
        ) {
            return Err(err(format!(
                "Failed to rebuild local projections from the saved event history: {e}"
            )));
        }
    }

    // Verify the rebuilt projections reached the fence.
    let mut lagging: Vec<String> = Vec::new();
    for name in REPAIR_REQUIRED_PROJECTORS {
        let cursor: i64 = conn
            .query_row(
                "SELECT last_applied_sequence FROM projection_state WHERE projector = ?1",
                params![name],
                |r| r.get(0),
            )
            .unwrap_or(-1);
        if cursor < repair_fence {
            lagging.push(name.to_string());
        }
    }
    if !lagging.is_empty() {
        return Err(err(format!(
            "Rebuilt local projections did not reach captured event fence {repair_fence}. \
             Lagging projectors: {}.",
            lagging.join(", ")
        )));
    }

    let snapshot = crate::orchestration_snapshot::snapshot_from_connection(&conn)?;
    conn.commit().map_err(|e| err(format!("Could not commit local repair: {e}")))?;
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_rolls_back_partial_history_and_can_be_repeated() {
        let mut db = Connection::open_in_memory().unwrap();
        crate::migrations::run_pending(&db).unwrap();
        db.execute_batch(
            "INSERT INTO projection_projects (project_id,title,workspace_root,scripts_json,created_at,updated_at)
                VALUES ('p','Imported','/sample','[]',datetime('now'),datetime('now'));
             INSERT INTO projection_threads (thread_id,project_id,title,created_at,updated_at)
                VALUES ('t','p','First draft',datetime('now'),datetime('now'));
             INSERT INTO orchestration_events (event_id,aggregate_kind,stream_id,stream_version,event_type,
                occurred_at,actor_kind,payload_json,metadata_json) VALUES
                ('one','thread','t',1,'thread.meta-updated',datetime('now'),'user','{\"title\":\"Recovered\"}','{}'),
                ('two','thread','t',2,'thread.proposed-plan-upserted',datetime('now'),'user',
                    '{\"proposedPlan\":{\"id\":\"plan\",\"planMarkdown\":\"Saved plan\"}}','{}'),
                ('three','thread','t',3,'thread.meta-updated',datetime('now'),'user','null','{}');"
        ).unwrap();
        let read = |conn: &Connection| {
            conn.query_row(
                "SELECT title, (SELECT count(*) FROM projection_thread_proposed_plans)
                 FROM projection_threads WHERE thread_id='t'",
                [], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            ).unwrap()
        };
        assert!(rebuild(&mut db).is_err());
        assert_eq!(read(&db), ("First draft".into(), 0));
        db.execute("DELETE FROM orchestration_events WHERE event_id='three'", []).unwrap();
        for _ in 0..2 {
            let snapshot = rebuild(&mut db).unwrap();
            assert_eq!(snapshot["projects"][0]["title"], "Imported");
            assert_eq!(read(&db), ("Recovered".into(), 1));
            assert_eq!(snapshot["snapshotSequence"], 2);
        }
    }
}
