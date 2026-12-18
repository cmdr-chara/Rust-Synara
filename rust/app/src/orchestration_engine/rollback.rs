use super::{
    Connection, Map, Value, WsErr, cancel_any_provider_turn, commit_events, err, json,
    open_state_rw, out_event, params, require_command_id, require_thread, s, thread_has_in_flight,
    thread_has_revert_in_progress, uuid_v4,
};

// ---- thread.checkpoint.revert / thread.conversation.rollback ----

pub(super) fn checkpoint_revert(command: &Map<String, Value>) -> Result<Value, WsErr> {
    require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let created_at = s(command, "createdAt").ok_or_else(|| err("missing createdAt"))?;
    let turn_count = command
        .get("turnCount")
        .and_then(Value::as_i64)
        .filter(|count| *count >= 0)
        .ok_or_else(|| err("Invalid checkpoint turn count."))?;
    let scope = s(command, "scope").unwrap_or_else(|| "thread".to_string());
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    let tx = rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| err(e.to_string()))?;
    require_thread(&conn, &thread_id)?;
    if let Some(replay) = super::command_receipt_verdict_on(&conn, command)? {
        return Ok(replay);
    }
    let root = workspace(&conn, &thread_id)?;
    if scope == "thread" {
        let (target, _) = revert_tail(&conn, &thread_id, turn_count)?;
        if s(command, "messageId").is_some_and(|expected| expected != target) {
            return Err(err("The selected checkpoint changed."));
        }
    } else if scope != "files" {
        return Err(err("Invalid revert scope."));
    }
    if thread_has_in_flight(&conn, &thread_id)? {
        return Err(err(format!(
            "Thread '{thread_id}' has an active turn. Interrupt the current turn before reverting checkpoints."
        )));
    }
    if thread_has_revert_in_progress(&conn, &thread_id)? {
        return Err(err(format!(
            "Thread '{thread_id}' already has a checkpoint revert in progress."
        )));
    }
    let activity_id = uuid_v4();
    let started = out_event(
        "thread.activity-appended",
        &thread_id,
        &created_at,
        json!({
            "threadId": thread_id,
            "activity": {
                "id": activity_id,
                "tone": "info",
                "kind": "checkpoint.revert.started",
                "summary": "Checkpoint revert started",
                "payload": {"turnCount": turn_count, "scope": scope},
                "turnId": null,
                "createdAt": created_at,
            }
        }),
    );
    let mut requested = out_event(
        "thread.checkpoint-revert-requested",
        &thread_id,
        &created_at,
        json!({"threadId": thread_id, "turnCount": turn_count, "scope": scope, "createdAt": created_at}),
    );
    requested.causation_event_id = Some(started.event_id.clone());
    let events = vec![started, requested];
    let seq = super::append_events(&tx, &events, command)?;
    super::append_activity_projection(&tx, &thread_id, &events[0].payload["activity"], seq - 1)?;
    tx.commit().map_err(|e| err(e.to_string()))?;
    crate::orchestration_reads::notify_domain_event();
    crate::checkpointing::spawn_revert(thread_id, turn_count, root, activity_id, scope);
    Ok(json!({ "sequence": seq }))
}

fn workspace(conn: &Connection, thread: &str) -> Result<std::path::PathBuf, WsErr> {
    crate::checkpointing::workspace(conn, thread)
        .map(Into::into)
        .ok_or_else(|| err("Cannot locate checkpoint workspace."))
}

pub(super) fn revert_tail(conn: &Connection, thread: &str, count: i64) -> Result<(String, Vec<String>), WsErr> {
    let (target, first): (String, i64) = conn.query_row(
        "SELECT m.message_id, t.rowid FROM projection_turns t
         JOIN projection_thread_messages m ON m.thread_id=t.thread_id AND m.role='user'
          AND (m.message_id=t.pending_message_id OR (t.pending_message_id IS NULL AND m.turn_id=t.turn_id))
         WHERE t.thread_id=?1 AND t.checkpoint_turn_count=?2+1
         ORDER BY m.created_at, m.message_id LIMIT 1",
        params![thread, count], |r| Ok((r.get(0)?, r.get(1)?)),
    ).map_err(|_| err("No message matches this checkpoint."))?;
    let mut stmt = conn.prepare(
        "SELECT turn_id FROM projection_turns WHERE thread_id=?1 AND rowid>=?2
         AND turn_id IS NOT NULL ORDER BY rowid"
    ).map_err(|e| err(e.to_string()))?;
    let ids = stmt.query_map(params![thread,first], |r| r.get(0))
        .map_err(|e| err(e.to_string()))?.collect::<Result<Vec<String>,_>>()
        .map_err(|e| err(e.to_string()))?;
    Ok((target, ids))
}

pub(super) fn rollback_event(thread: &str, message: &str, removed: &[String], at: &str, editing: bool) -> super::OutEvent {
    out_event("thread.conversation-rolled-back", thread, at,
        json!({"threadId":thread, "messageId":message, "removedTurnIds":removed,
               "numTurns":removed.len(), "skipAttachmentPrune":editing, "resetContinuation":true}))
}

pub(super) fn edit_workspace(
    conn: &Connection, thread: &str, removed: &[String],
) -> Result<Option<crate::checkpointing::EditPatch>, WsErr> {
    let Some(turn) = removed.first() else { return Ok(None) };
    let count: Option<i64> = conn.query_row(
        "SELECT checkpoint_turn_count FROM projection_turns WHERE thread_id=?1 AND turn_id=?2",
        params![thread, turn], |r| r.get(0),
    ).map_err(|e| err(e.to_string()))?;
    let Some(count) = count else { return Ok(None) };
    crate::checkpointing::EditPatch::prepare(workspace(conn, thread)?, thread, turn, count)
}

pub(super) fn prune_tail(
    conn: &Connection, thread: &str, message: &str, removed: &[String],
    sequence: i64, at: &str, editing: bool,
) -> Result<(), WsErr> {
    apply_conversation_rollback_projection(conn, thread, message, removed, sequence, at, !editing)?;
    reset_continuation(conn, thread, message)
}

// The previous provider cursor still contains the discarded messages. Keep
// account and launch bindings, but open a fresh session on the next turn.
pub(super) fn reset_continuation(conn: &Connection, thread: &str, message: &str) -> Result<(), WsErr> {
    conn.execute("DELETE FROM projection_turns WHERE thread_id=?1 AND pending_message_id=?2 AND turn_id IS NULL",
        params![thread, message]).map_err(|e| err(e.to_string()))?;
    conn.execute("DELETE FROM checkpoint_diff_blobs WHERE thread_id=?1 AND to_turn_count >
         (SELECT COALESCE(MAX(checkpoint_turn_count),0) FROM projection_turns WHERE thread_id=?1)",
        params![thread]).map_err(|e| err(e.to_string()))?;
    conn.execute("UPDATE projection_thread_sessions SET provider_thread_id=NULL, provider_session_id=NULL,
        active_turn_id=NULL, status='stopped' WHERE thread_id=?1", params![thread]).map_err(|e| err(e.to_string()))?;
    conn.execute("UPDATE provider_session_runtime SET resume_cursor_json=NULL, status='stopped' WHERE thread_id=?1",
        params![thread]).map_err(|e| err(e.to_string()))?;
    Ok(())
}

pub(super) fn conversation_rollback(command: &Map<String, Value>) -> Result<Value, WsErr> {
    require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let created_at = s(command, "createdAt").ok_or_else(|| err("missing createdAt"))?;
    let message_id = s(command, "messageId").ok_or_else(|| err("missing messageId"))?;
    let num_turns = command.get("numTurns").and_then(Value::as_i64).unwrap_or(0);
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    require_thread(&conn, &thread_id)?;
    if thread_has_revert_in_progress(&conn, &thread_id)? {
        return Err(err(format!(
            "Thread '{thread_id}' already has a checkpoint revert in progress."
        )));
    }
    // Read-model message order: insertion order (created_at, then id).
    let mut st = conn
        .prepare(
            "SELECT message_id, role, turn_id FROM projection_thread_messages \
             WHERE thread_id = ?1 ORDER BY created_at, message_id",
        )
        .map_err(|e| err(e.to_string()))?;
    let messages: Vec<(String, String, Option<String>)> = st
        .query_map(params![thread_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .map_err(|e| err(e.to_string()))?
        .collect::<Result<_, _>>()
        .map_err(|e| err(e.to_string()))?;
    let target_index = messages.iter().position(|(id, _, _)| id == &message_id);
    let target_index = match target_index {
        Some(i) if messages[i].1 == "user" => i,
        _ => {
            return Err(err(
                "Conversation rollback must target an existing user message.",
            ));
        }
    };
    let mut removed_turns: Vec<String> = Vec::new();
    for (_, _, turn_id) in &messages[target_index..] {
        if let Some(t) = turn_id {
            if !removed_turns.contains(t) {
                removed_turns.push(t.clone());
            }
        }
    }
    if num_turns <= 0 || removed_turns.len() as i64 != num_turns {
        return Err(err(format!(
            "Conversation rollback requested {num_turns} turn(s), but target message '{message_id}' would remove {} turn(s).",
            removed_turns.len()
        )));
    }
    let events = vec![out_event(
        "thread.conversation-rollback-requested",
        &thread_id,
        &created_at,
        json!({"threadId": thread_id, "messageId": message_id, "numTurns": num_turns, "createdAt": created_at}),
    )];
    let seq = commit_events(&conn, &events, command)?;
    cancel_any_provider_turn(&thread_id);
    Ok(json!({ "sequence": seq }))
}

/// Collect the managed attachment ids still referenced by a thread's kept
/// messages, mirroring upstream collectThreadAttachmentRelativePaths followed
/// by the `att_v2_` filter used before markUnreferencedClaimedForCleanup.
pub(super) fn collect_retained_managed_attachment_ids(
    conn: &Connection,
    thread_id: &str,
) -> Vec<String> {
    let mut retained = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let Ok(mut statement) =
        conn.prepare("SELECT attachments_json FROM projection_thread_messages WHERE thread_id=?1")
    else {
        return retained;
    };
    let Ok(rows) = statement.query_map(params![thread_id], |row| row.get::<_, Option<String>>(0))
    else {
        return retained;
    };
    for row in rows.flatten().flatten() {
        let Ok(Value::Array(attachments)) = serde_json::from_str::<Value>(&row) else {
            continue;
        };
        for attachment in attachments {
            let Some(object) = attachment.as_object() else {
                continue;
            };
            let kind = object.get("type").and_then(Value::as_str).unwrap_or("");
            if kind != "image" && kind != "file" {
                continue;
            }
            let Some(id) = object.get("id").and_then(Value::as_str) else {
                continue;
            };
            if id.starts_with("att_v2_") && seen.insert(id.to_string()) {
                retained.push(id.to_string());
            }
        }
    }
    retained
}

pub(super) fn apply_conversation_rollback_projection(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
    removed_turn_ids: &[String],
    event_sequence: i64,
    occurred_at: &str,
    prune_attachments: bool,
) -> Result<(), WsErr> {
    let target: Option<(String, String)> = conn
        .query_row(
            "SELECT created_at, message_id FROM projection_thread_messages \
             WHERE thread_id=?1 AND message_id=?2 AND role='user'",
            params![thread_id, message_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    let messages_changed = target.is_some();
    if let Some((target_created, target_id)) = target {
        conn.execute(
            "DELETE FROM projection_thread_messages \
             WHERE thread_id=?1 AND (created_at > ?2 OR (created_at = ?2 AND message_id >= ?3))",
            params![thread_id, target_created, target_id],
        )
        .map_err(|e| err(format!("rollback messages: {e}")))?;
        conn.execute(
            "DELETE FROM message_text_chunks \
             WHERE thread_id=?1 AND message_id NOT IN (SELECT message_id FROM projection_thread_messages WHERE thread_id=?1)",
            params![thread_id],
        )
        .ok();
        conn.execute(
            "DELETE FROM message_text_segments \
             WHERE thread_id=?1 AND message_id NOT IN (SELECT message_id FROM projection_thread_messages WHERE thread_id=?1)",
            params![thread_id],
        )
        .ok();
    }
    for turn_id in removed_turn_ids {
        conn.execute(
            "DELETE FROM projection_turns WHERE thread_id=?1 AND turn_id=?2",
            params![thread_id, turn_id],
        )
        .map_err(|e| err(format!("rollback turns: {e}")))?;
        conn.execute(
            "DELETE FROM projection_thread_activities WHERE thread_id=?1 AND turn_id=?2",
            params![thread_id, turn_id],
        )
        .map_err(|e| err(format!("rollback activities: {e}")))?;
        conn.execute(
            "DELETE FROM projection_thread_proposed_plans WHERE thread_id=?1 AND turn_id=?2",
            params![thread_id, turn_id],
        )
        .map_err(|e| err(format!("rollback plans: {e}")))?;
    }
    conn.execute(
        "UPDATE projection_thread_messages SET text_event_sequence=?2 WHERE thread_id=?1",
        params![thread_id, event_sequence],
    )
    .ok();
    if messages_changed && prune_attachments {
        crate::attachments_http::ensure_managed_schema(conn);
        let retained = collect_retained_managed_attachment_ids(conn, thread_id);
        crate::attachments_http::mark_unreferenced_claimed_for_cleanup(
            conn,
            thread_id,
            &retained,
            "projection-pruned",
            occurred_at,
        )
        .map_err(|e| err(format!("mark managed attachment cleanup: {e}")))?;
    }
    let latest_user: Option<String> = conn
        .query_row(
            "SELECT MAX(created_at) FROM projection_thread_messages WHERE thread_id=?1 AND role='user'",
            params![thread_id],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    let latest_turn: Option<String> = conn
        .query_row(
            "SELECT turn_id FROM projection_turns WHERE thread_id=?1 ORDER BY requested_at DESC LIMIT 1",
            params![thread_id],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    let actionable: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM projection_thread_proposed_plans WHERE thread_id=?1 AND implemented_at IS NULL",
            params![thread_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let pending_approvals: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM projection_pending_interactions \
             WHERE thread_id=?1 AND status IN ('pending', 'retryable') \
               AND interaction_kind='approval'",
            params![thread_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let pending_inputs: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM projection_pending_interactions \
             WHERE thread_id=?1 AND status IN ('pending', 'retryable') \
               AND interaction_kind='userInput'",
            params![thread_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    conn.execute(
        "UPDATE projection_threads SET latest_turn_id=?2, latest_user_message_at=?3, latest_human_message_at=?3, \
         has_actionable_proposed_plan=?4, pending_approval_count=?5, pending_user_input_count=?6, updated_at=?7 \
         WHERE thread_id=?1",
        params![thread_id, latest_turn, latest_user, actionable > 0, pending_approvals, pending_inputs, occurred_at],
    )
    .map_err(|e| err(format!("rollback thread summary: {e}")))?;
    Ok(())
}

pub(super) fn conversation_rollback_complete(command: &Map<String, Value>) -> Result<Value, WsErr> {
    require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let created_at = s(command, "createdAt").ok_or_else(|| err("missing createdAt"))?;
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    require_thread(&conn, &thread_id)?;
    let mut payload = Map::new();
    payload.insert("threadId".into(), json!(thread_id));
    for k in [
        "messageId",
        "numTurns",
        "removedTurnIds",
        "skipAttachmentPrune",
    ] {
        if let Some(v) = command.get(k) {
            payload.insert(k.to_string(), v.clone());
        }
    }
    let rollback_payload = payload.clone();
    let events = vec![out_event(
        "thread.conversation-rolled-back",
        &thread_id,
        &created_at,
        Value::Object(payload),
    )];
    let seq = commit_events(&conn, &events, command)?;
    let removed_turn_ids: Vec<String> = rollback_payload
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
    let prune_attachments = rollback_payload.get("numTurns").and_then(Value::as_i64) != Some(0)
        && rollback_payload
            .get("skipAttachmentPrune")
            .and_then(Value::as_bool)
            != Some(true);
    if let Some(message_id) = rollback_payload.get("messageId").and_then(Value::as_str) {
        apply_conversation_rollback_projection(
            &conn,
            &thread_id,
            message_id,
            &removed_turn_ids,
            seq,
            &created_at,
            prune_attachments,
        )?;
    }
    Ok(json!({ "sequence": seq }))
}
