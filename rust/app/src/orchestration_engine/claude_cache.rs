use super::{
    Connection, Map, Value, WsErr, append_completion_context, capture_test_provider_send,
    commit_events, err, handle, iso_ms, iso_now_ms, json, json_to_sql, open_state_rw, out_event,
    params, peek_transient_claude_environment, require_command_id, require_thread, s,
    settle_send_completion_context, sidechat_expired, take_transient_claude_environment,
    test_provider_send_capture_active, test_provider_turns_suppressed, update_projection, uuid_v4,
};

const CLAUDE_LARGE_CONTEXT_TOKENS: f64 = 100_000.0;
const CLAUDE_RESUME_REVIEW_IDLE_SECONDS: i64 = 70 * 60;

pub(super) fn assess_claude_cache(observation: &Value, now_ms: i64) -> (String, Option<i64>, bool) {
    let timestamp = |key: &str| {
        observation
            .get(key)
            .and_then(Value::as_str)
            .and_then(iso_ms)
    };
    let assessment = synara_claude_cache::Observation {
        state: observation
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown"),
        observed_at: timestamp("observedAt"),
        last_response_at: timestamp("lastResponseAt"),
        cache_reference_at: timestamp("cacheReferenceAt"),
        ttl_seconds: observation.get("ttlSeconds").and_then(Value::as_f64),
        partial_ttl_seconds: observation.get("partialTtlSeconds").and_then(Value::as_f64),
    }
    .assess(now_ms);
    let requires_confirmation = assessment
        .idle_seconds
        .is_some_and(|idle| idle >= CLAUDE_RESUME_REVIEW_IDLE_SECONDS)
        && observation
            .get("contextTokens")
            .and_then(Value::as_f64)
            .is_some_and(|tokens| tokens >= CLAUDE_LARGE_CONTEXT_TOKENS);
    (
        assessment.state.to_owned(),
        assessment.idle_seconds,
        requires_confirmation,
    )
}

pub(super) fn claude_cache_observation_for_thread(
    conn: &Connection,
    thread_id: &str,
) -> Option<Value> {
    if let Some(observation) = crate::claude_runner::cache_observation(thread_id) {
        return Some(observation);
    }
    // The runner mirrors the same observation into context-window.updated.
    // That durable row is the restart fallback; a post-compaction update has
    // no claudeCache object and therefore correctly yields no evidence.
    let payload: Option<String> = conn
        .query_row(
            "SELECT payload_json FROM projection_thread_activities              WHERE thread_id = ?1 AND kind = 'context-window.updated'              ORDER BY sequence DESC LIMIT 1",
            params![thread_id],
            |row| row.get(0),
        )
        .ok();
    payload
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|payload| payload.get("claudeCache").cloned())
        .filter(|cache| cache.is_object())
}

pub(super) fn claude_cache_set(command: &Map<String, Value>) -> Result<Value, WsErr> {
    require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let created_at = s(command, "createdAt").ok_or_else(|| err("missing createdAt"))?;
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    let thread = require_thread(&conn, &thread_id)?;
    let hold = command.get("hold").cloned().unwrap_or(Value::Null);
    if !hold.is_null() {
        let hold_session = hold.get("session").cloned().unwrap_or(Value::Null);
        let review = command.get("review").cloned().unwrap_or(Value::Null);
        let review_valid = if review.is_null() {
            true
        } else {
            let status_ok = review.get("status").and_then(Value::as_str) == Some("pending");
            let msg_id = review
                .get("messageId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let msg_exists: bool = conn
                .query_row(
                    "SELECT COUNT(*) FROM projection_thread_messages \
                     WHERE thread_id = ?1 AND message_id = ?2 AND role = 'user'",
                    params![thread_id, msg_id],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0)
                > 0;
            status_ok && msg_exists
        };
        let rejected = thread.deleted_at.is_some()
            || thread.archived_at.is_some()
            || sidechat_expired(&conn, &thread_id)
            || hold_session.get("threadId").and_then(Value::as_str) != Some(thread_id.as_str())
            || hold_session.get("status").and_then(Value::as_str) != Some("ready")
            || !review_valid;
        if rejected {
            return Err(err("Command produced no events."));
        }
    }
    if let Some(expected) = command.get("expectedReviewId") {
        let current = thread
            .claude_cache_review
            .as_ref()
            .and_then(|r| serde_json::from_str::<Value>(r).ok())
            .and_then(|v| v.get("reviewId").cloned())
            .unwrap_or(Value::Null);
        if &current != expected {
            return Err(err("Command produced no events."));
        }
    }
    let review = command.get("review").cloned().unwrap_or(Value::Null);
    let review_ev = out_event(
        "thread.claude-cache-set",
        &thread_id,
        &created_at,
        json!({"threadId": thread_id, "review": review, "updatedAt": created_at}),
    );
    let mut events = vec![review_ev];
    if !hold.is_null() {
        let mut sess_ev = out_event(
            "thread.session-set",
            &thread_id,
            &created_at,
            json!({"threadId": thread_id, "session": hold.get("session").cloned().unwrap_or(Value::Null)}),
        );
        sess_ev.causation_event_id = Some(events[0].event_id.clone());
        events.push(sess_ev);
    }
    let seq = commit_events(&conn, &events, command)?;
    update_projection(
        &conn,
        &thread_id,
        &[
            ("claude_cache_review_json", review),
            ("updated_at", json!(created_at)),
        ],
    )?;
    if events.len() == 2 {
        let session = events[1]
            .payload
            .get("session")
            .cloned()
            .unwrap_or(Value::Null);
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
    }
    Ok(json!({ "sequence": seq }))
}

fn claude_cache_review_thread(conn: &Connection, thread_id: &str) -> Option<Value> {
    conn.query_row(
        "SELECT claude_cache_review_json FROM projection_threads WHERE thread_id = ?1",
        params![thread_id],
        |r| r.get::<_, Option<String>>(0),
    )
    .ok()
    .flatten()
    .and_then(|j| serde_json::from_str(&j).ok())
    .filter(|v: &Value| !v.is_null())
}

const LOST_CLAUDE_COMPACTION_ERROR: &str = "Compaction completion was not recorded. The saved message remains held; compaction was not retried.";
const CLAUDE_COMPACTION_BOUNDARY_ERROR: &str = "Native compaction did not complete with a confirmed context boundary. The saved message was not sent.";
const CLAUDE_CACHE_SEND_UNCERTAIN_ERROR: &str = "The send could not be confirmed and was not retried. Claude did not acknowledge the saved message.";

fn claude_cache_review_current(
    conn: &Connection,
    thread_id: &str,
    review_id: &str,
) -> Option<Value> {
    claude_cache_review_thread(conn, thread_id)
        .filter(|current| current.get("reviewId").and_then(Value::as_str) == Some(review_id))
}

fn claude_cache_held_turn(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
) -> Option<(Option<String>, String)> {
    conn.query_row(
        "SELECT turn_id, state FROM projection_turns
             WHERE thread_id = ?1 AND pending_message_id = ?2
             ORDER BY rowid DESC LIMIT 1",
        params![thread_id, message_id],
        |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?)),
    )
    .ok()
}

pub(super) fn cache_reviewed_interrupted_turn(conn: &Connection, thread_id: &str) -> bool {
    // Only the internal compaction control turn must be excluded from the
    // generic crash continuation. An accepted user turn may be continued by
    // the ordinary orphan-resume path: that sends a continuation prompt, not
    // the held user text again.
    conn.query_row(
        "SELECT pending_message_id FROM projection_turns
             WHERE thread_id = ?1 AND state = 'interrupted' AND pending_message_id IS NOT NULL
             ORDER BY rowid DESC LIMIT 1",
        params![thread_id],
        |row| row.get::<_, String>(0),
    )
    .map(|message_id| message_id.starts_with("claude-cache-compaction:"))
    .unwrap_or(false)
}

fn latest_claude_cache_review_journal(conn: &Connection, thread_id: &str) -> Option<Option<Value>> {
    let mut statement = conn
        .prepare(
            "SELECT payload_json FROM orchestration_events
             WHERE stream_id = ?1 AND event_type = 'thread.claude-cache-set'
             ORDER BY rowid DESC",
        )
        .ok()?;
    let rows = statement
        .query_map(params![thread_id], |row| row.get::<_, String>(0))
        .ok()?;
    for raw in rows.flatten() {
        let Ok(payload) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if payload.get("threadId").and_then(Value::as_str) != Some(thread_id) {
            continue;
        }
        let review = payload.get("review").cloned().unwrap_or(Value::Null);
        return Some(if review.is_null() { None } else { Some(review) });
    }
    None
}

fn latest_claude_cache_response(
    conn: &Connection,
    thread_id: &str,
    review_id: &str,
) -> Option<(i64, String)> {
    let mut statement = conn
        .prepare(
            "SELECT rowid, payload_json FROM orchestration_events
             WHERE stream_id = ?1 AND event_type = 'thread.claude-cache-response-requested'
             ORDER BY rowid DESC",
        )
        .ok()?;
    let rows = statement
        .query_map(params![thread_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .ok()?;
    for row in rows.flatten() {
        let Ok(payload) = serde_json::from_str::<Value>(&row.1) else {
            continue;
        };
        if payload
            .get("review")
            .and_then(|review| review.get("reviewId"))
            .and_then(Value::as_str)
            != Some(review_id)
        {
            continue;
        }
        if let Some(decision) = payload.get("decision").and_then(Value::as_str) {
            return Some((row.0, decision.to_string()));
        }
    }
    None
}

fn claude_cache_set_server_command(
    thread_id: &str,
    review: Value,
    expected_review_id: Option<&str>,
    created_at: &str,
) -> Map<String, Value> {
    let mut command = Map::new();
    command.insert(
        "commandId".into(),
        json!(format!(
            "server:claude-cache-set:{}:{}",
            thread_id,
            uuid_v4()
        )),
    );
    command.insert("threadId".into(), json!(thread_id));
    command.insert("review".into(), review);
    if let Some(expected) = expected_review_id {
        command.insert("expectedReviewId".into(), json!(expected));
    }
    command.insert("createdAt".into(), json!(created_at));
    command
}

fn clear_claude_cache_review(
    thread_id: &str,
    review_id: &str,
    created_at: &str,
) -> Result<(), WsErr> {
    let command =
        claude_cache_set_server_command(thread_id, Value::Null, Some(review_id), created_at);
    claude_cache_set(&command).map(|_| ())
}

fn discard_transient_claude_environment(thread_id: &str, review: &Value) {
    if let Some(message_id) = review.get("messageId").and_then(Value::as_str) {
        let _ = take_transient_claude_environment(thread_id, message_id);
    }
}

/// Drop the durable null-turn send intent for a held message that was
/// cancelled before any provider turn bound it. The user message itself stays
/// in the transcript.
pub(super) fn discard_claude_cache_held_intent(thread_id: &str, review: &Value) {
    let Some(message_id) = review.get("messageId").and_then(Value::as_str) else {
        return;
    };
    if let Ok(conn) = open_state_rw() {
        let _ = conn.execute(
            "DELETE FROM projection_turns \
             WHERE thread_id = ?1 AND pending_message_id = ?2 \
               AND turn_id IS NULL AND state = 'pending'",
            params![thread_id, message_id],
        );
    }
}

fn fail_claude_cache_review(
    thread_id: &str,
    review: &Value,
    error_message: &str,
    created_at: &str,
) -> Result<(), WsErr> {
    let mut failed = review.as_object().cloned().unwrap_or_default();
    failed.insert("status".into(), json!("failed"));
    failed.insert("error".into(), json!(error_message));
    let review_id = review
        .get("reviewId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let command = claude_cache_set_server_command(
        thread_id,
        Value::Object(failed),
        Some(&review_id),
        created_at,
    );
    let result = claude_cache_set(&command).map(|_| ());
    if result.is_ok() {
        discard_transient_claude_environment(thread_id, review);
    }
    result
}

fn uncertain_claude_cache_review(
    thread_id: &str,
    review: &Value,
    error_message: &str,
    created_at: &str,
) -> Result<(), WsErr> {
    let mut uncertain = review.as_object().cloned().unwrap_or_default();
    uncertain.insert("status".into(), json!("uncertain"));
    uncertain.insert("error".into(), json!(error_message));
    let review_id = review
        .get("reviewId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let command = claude_cache_set_server_command(
        thread_id,
        Value::Object(uncertain),
        Some(&review_id),
        created_at,
    );
    claude_cache_set(&command).map(|_| ())
}

fn claude_cache_source_created_at(source: Option<&Value>) -> Option<String> {
    source
        .and_then(|payload| payload.get("createdAt"))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
}

fn claude_cache_transient_environment(source: Option<&Value>, consume: bool) -> Option<Value> {
    let payload = source?;
    let thread_id = payload.get("threadId").and_then(Value::as_str)?;
    let message_id = payload.get("messageId").and_then(Value::as_str)?;
    if consume {
        take_transient_claude_environment(thread_id, message_id)
    } else {
        peek_transient_claude_environment(thread_id, message_id)
    }
}

fn claude_cache_turn_overrides(
    source: Option<&Value>,
    consume_transient_environment: bool,
) -> crate::claude_runner::ClaudeTurnOverrides {
    crate::claude_runner::ClaudeTurnOverrides {
        model_selection: source
            .and_then(|payload| payload.get("modelSelection"))
            .filter(|value| value.is_object())
            .cloned(),
        runtime_mode: source
            .and_then(|payload| payload.get("runtimeMode"))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string),
        binary_path: source
            .and_then(|payload| payload.pointer("/providerOptions/claudeAgent/binaryPath"))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string),
        home_path: source
            .and_then(|payload| payload.pointer("/providerOptions/claudeAgent/homePath"))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string),
        interaction_mode: source
            .and_then(|payload| payload.get("interactionMode"))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string),
        permission_mode: source
            .and_then(|payload| payload.pointer("/providerOptions/claudeAgent/permissionMode"))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string),
        max_thinking_tokens: source
            .and_then(|payload| payload.pointer("/providerOptions/claudeAgent/maxThinkingTokens"))
            .and_then(Value::as_u64),
        enable_artifacts: source
            .and_then(|payload| payload.pointer("/providerOptions/claudeAgent/enableArtifacts"))
            .and_then(Value::as_bool),
        environment: claude_cache_transient_environment(source, consume_transient_environment)
            .or_else(|| {
                source
                    .and_then(|payload| payload.pointer("/providerOptions/claudeAgent/environment"))
                    .filter(|value| value.is_object())
                    .cloned()
            }),
    }
}

fn start_claude_held_turn(
    thread_id: String,
    message_id: String,
    text: String,
    cwd: String,
    overrides: crate::claude_runner::ClaudeTurnOverrides,
) -> bool {
    if let Some(accepted) =
        capture_test_provider_send("claudeAgent", &thread_id, &message_id, &text)
    {
        return accepted;
    }
    if test_provider_turns_suppressed() {
        return false;
    }
    crate::claude_runner::start_turn_with_config(thread_id, message_id, text, cwd, None, overrides);
    true
}

fn start_held_claude_message(
    thread_id: &str,
    message_id: &str,
    source: Option<&Value>,
    completion_event_sequence: Option<i64>,
) -> Result<(), WsErr> {
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    let text: Option<String> = conn
        .query_row(
            "SELECT text FROM projection_thread_messages \
             WHERE thread_id = ?1 AND message_id = ?2 AND role = 'user'",
            params![thread_id, message_id],
            |row| row.get(0),
        )
        .ok();
    let Some(text) = text else {
        return Err(err("The saved message is unavailable. Nothing was sent."));
    };
    if crate::claude_runner::has_running_turn(thread_id) {
        return Err(err("Claude is busy. Nothing was sent."));
    }
    let cwd: Option<String> = conn
        .query_row(
            "SELECT p.workspace_root FROM projection_projects p \
             JOIN projection_threads t ON t.project_id = p.project_id \
             WHERE t.thread_id = ?1",
            params![thread_id],
            |row| row.get(0),
        )
        .ok();
    let Some(cwd) = cwd else {
        return Err(err("The saved message is unavailable. Nothing was sent."));
    };
    // Persist the send intent before spawning the runner. The runner adopts
    // this null-turn row before it can spawn or reuse a provider process, so
    // after a restart the presence/absence of a bound turn id is reliable
    // evidence for exactly-once recovery.
    if claude_cache_held_turn(&conn, thread_id, message_id).is_none() {
        // The continuation replays the original turn-start event: its request
        // timestamp stays durable while adoption supplies the real start time.
        let requested_at = claude_cache_source_created_at(source).unwrap_or_else(iso_now_ms);
        conn.execute(
            "INSERT INTO projection_turns
             (thread_id, turn_id, pending_message_id, assistant_message_id, state,
              requested_at, checkpoint_files_json)
             VALUES (?1, NULL, ?2, NULL, 'pending', ?3, '[]')",
            params![thread_id, message_id, requested_at],
        )
        .map_err(|e| err(format!("cache review send intent: {e}")))?;
    }
    let (start_text, claimed) = match completion_event_sequence {
        Some(event_sequence) => {
            let dispatch_origin = source
                .and_then(|payload| payload.get("dispatchOrigin"))
                .and_then(Value::as_str)
                .unwrap_or("user");
            let dispatch_mode = source
                .and_then(|payload| payload.get("dispatchMode"))
                .and_then(Value::as_str)
                .unwrap_or("queue");
            let review_target = source.and_then(|payload| payload.get("reviewTarget"));
            append_completion_context(
                &conn,
                thread_id,
                message_id,
                &text,
                event_sequence,
                dispatch_origin,
                dispatch_mode,
                review_target,
            )
        }
        None => (text, false),
    };
    let accepted = start_claude_held_turn(
        thread_id.to_string(),
        message_id.to_string(),
        start_text,
        cwd,
        claude_cache_turn_overrides(source, true),
    );
    if let (Some(event_sequence), true) = (completion_event_sequence, claimed) {
        settle_send_completion_context(&conn, event_sequence, accepted);
    }
    if !accepted {
        return Err(err(
            "The saved message could not be started. Nothing was sent.",
        ));
    }
    Ok(())
}

/// Clear the hold only when the saved message is bound to a real turn. Until
/// then a crash is safe: the null-turn intent above proves the provider could
/// not have received the text, so startup recovery may retry it.
fn spawn_claude_cache_send_watchdog(
    thread_id: String,
    review: Value,
    message_id: String,
    cancellation_fence: Option<i64>,
) {
    if test_provider_send_capture_active() {
        return;
    }
    std::thread::spawn(move || {
        let review_id = review
            .get("reviewId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        for _ in 0..100 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            let Ok(conn) = open_state_rw() else {
                continue;
            };
            let Some(current) = claude_cache_review_current(&conn, &thread_id, &review_id) else {
                return;
            };
            if !matches!(
                current.get("status").and_then(Value::as_str),
                Some("responding") | Some("compacting") | Some("uncertain")
            ) {
                return;
            }
            let Some((turn_id, _state)) = claude_cache_held_turn(&conn, &thread_id, &message_id)
            else {
                if cancellation_fence
                    .is_some_and(|since| claude_cache_cancelled_after(&conn, &thread_id, since))
                {
                    crate::claude_runner::cancel_turn(&thread_id);
                    let now = crate::todo::iso_now_ms();
                    let _ = fail_claude_cache_review(
                        &thread_id,
                        &current,
                        "The saved send was cancelled before delivery.",
                        &now,
                    );
                    return;
                }
                continue;
            };
            if turn_id.is_some() {
                let now = crate::todo::iso_now_ms();
                match clear_claude_cache_review(&thread_id, &review_id, &now) {
                    Ok(()) => return,
                    Err(error) => {
                        // Provider completion and the continuation binding are
                        // written by another runner thread. A brief SQLite
                        // writer collision must not strand the accepted review:
                        // the poll loop is already bounded, so retry instead
                        // of consuming the single continuation attempt.
                        eprintln!(
                            "orchestration: retrying Claude cache review clear after failure: {}",
                            error.0
                        );
                        continue;
                    }
                }
            }
            if cancellation_fence
                .is_some_and(|since| claude_cache_cancelled_after(&conn, &thread_id, since))
            {
                crate::claude_runner::cancel_turn(&thread_id);
                let now = crate::todo::iso_now_ms();
                let _ = fail_claude_cache_review(
                    &thread_id,
                    &current,
                    "The saved send was cancelled before delivery.",
                    &now,
                );
                return;
            }
        }
        let now = crate::todo::iso_now_ms();
        let _ = uncertain_claude_cache_review(
            &thread_id,
            &review,
            CLAUDE_CACHE_SEND_UNCERTAIN_ERROR,
            &now,
        );
    });
}

fn start_claude_cache_compaction(
    thread_id: &str,
    turn_id: &str,
    source: Option<&Value>,
) -> Result<(), WsErr> {
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    if crate::claude_runner::has_running_turn(thread_id) {
        return Err(err(
            "Native compaction is unavailable or Claude still has active work. The saved message was not sent.",
        ));
    }
    let cwd: Option<String> = conn
        .query_row(
            "SELECT p.workspace_root FROM projection_projects p \
             JOIN projection_threads t ON t.project_id = p.project_id \
             WHERE t.thread_id = ?1",
            params![thread_id],
            |row| row.get(0),
        )
        .ok();
    let Some(cwd) = cwd else {
        return Err(err(
            "Native compaction is unavailable or Claude still has active work. The saved message was not sent.",
        ));
    };
    crate::claude_runner::start_turn_with_config(
        thread_id.to_string(),
        format!("claude-cache-compaction:{turn_id}"),
        "/compact".to_string(),
        cwd,
        Some(turn_id.to_string()),
        claude_cache_turn_overrides(source, false),
    );
    Ok(())
}

fn claude_cache_compaction_succeeded(conn: &Connection, thread_id: &str, turn_id: &str) -> bool {
    let mut statement = match conn.prepare(
        "SELECT payload_json FROM projection_thread_activities \
         WHERE thread_id = ?1 AND turn_id = ?2 AND kind = 'context-compaction' \
         ORDER BY sequence DESC",
    ) {
        Ok(statement) => statement,
        Err(_) => return false,
    };
    let rows = statement.query_map(params![thread_id, turn_id], |row| row.get::<_, String>(0));
    let Ok(rows) = rows else {
        return false;
    };
    rows.flatten().any(|raw| {
        serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|payload| {
                payload
                    .get("state")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .as_deref()
            == Some("compacted")
    })
}

fn claude_cache_compacted_command(
    thread_id: &str,
    review_id: &str,
    turn_id: &str,
    created_at: &str,
) -> Map<String, Value> {
    let mut command = Map::new();
    command.insert("type".into(), json!("thread.claude-cache.compacted"));
    command.insert(
        "commandId".into(),
        json!(format!(
            "server:claude-cache-compacted:{review_id}:{turn_id}"
        )),
    );
    command.insert("threadId".into(), json!(thread_id));
    command.insert("reviewId".into(), json!(review_id));
    command.insert("turnId".into(), json!(turn_id));
    command.insert("createdAt".into(), json!(created_at));
    command
}

/// Release the held message after the compaction terminal is authoritative.
/// The review/turn check is the cancellation fence: archive, user recovery, or
/// a newer review must not let an old continuation send text. Successful
/// compaction dispatches the idempotent compacted command so the fresh
/// response event is journaled before the continuation claims its sequence.
fn release_claude_cache_compacted_message(
    thread_id: &str,
    review: &Value,
    turn_id: &str,
    created_at: &str,
) -> bool {
    let review_id = review.get("reviewId").and_then(Value::as_str).unwrap_or("");
    let Ok(conn) = open_state_rw() else {
        return false;
    };
    let Some(current) = claude_cache_review_current(&conn, thread_id, review_id) else {
        return false;
    };
    if current.get("compactionTurnId").and_then(Value::as_str) != Some(turn_id)
        || !matches!(
            current.get("status").and_then(Value::as_str),
            Some("compacting") | Some("uncertain")
        )
    {
        return false;
    }
    if claude_cache_thread_unavailable(&conn, thread_id) {
        let _ = fail_claude_cache_review(
            thread_id,
            review,
            "This task is unavailable. The saved message was not sent.",
            created_at,
        );
        return true;
    }
    if claude_cache_compaction_cancelled(&conn, thread_id, &current)
        || claude_cache_compaction_cancelled(&conn, thread_id, review)
    {
        let _ = fail_claude_cache_review(
            thread_id,
            review,
            "Claude compaction preparation was cancelled. Try again.",
            created_at,
        );
        return true;
    }
    drop(conn);
    let command = claude_cache_compacted_command(thread_id, review_id, turn_id, created_at);
    match handle("orchestration.dispatchCommand", &Value::Object(command)) {
        Ok(_) => true,
        // Upstream swallows COMMAND_PRODUCED_NO_EVENTS for the stable
        // compacted command: another writer already settled this review.
        Err(error) if error.0 == "Command produced no events." => true,
        Err(error) => {
            let _ = fail_claude_cache_review(thread_id, review, &error.0, created_at);
            true
        }
    }
}

/// Rust's provider runners are started directly rather than through the
/// upstream event reactor. This small watcher is the continuation edge for a
/// cache-review compaction: once its explicit turn settles, the held user
/// message is released as a fresh Claude turn.
fn spawn_claude_cache_compaction_watchdog(thread_id: String, review: Value, turn_id: String) {
    if test_provider_send_capture_active() {
        return;
    }
    std::thread::spawn(move || {
        for _ in 0..2400 {
            std::thread::sleep(std::time::Duration::from_millis(250));
            let Ok(conn) = open_state_rw() else {
                continue;
            };
            let state: Option<String> = conn
                .query_row(
                    "SELECT state FROM projection_turns WHERE thread_id = ?1 AND turn_id = ?2",
                    params![thread_id, turn_id],
                    |row| row.get(0),
                )
                .ok();
            let Some(state) = state else {
                continue;
            };
            if matches!(state.as_str(), "pending" | "running") {
                if claude_cache_compaction_cancelled(&conn, &thread_id, &review) {
                    // Cancellation events revoke the compaction consent even
                    // when they did not originate from the compact control
                    // row itself. Stop the native control turn as well; the
                    // saved user message must not be released afterwards.
                    crate::claude_runner::cancel_turn(&thread_id);
                    let now = crate::todo::iso_now_ms();
                    let _ = fail_claude_cache_review(
                        &thread_id,
                        &review,
                        "Claude compaction preparation was cancelled. Try again.",
                        &now,
                    );
                    return;
                }
                continue;
            }
            let now = crate::todo::iso_now_ms();
            if claude_cache_compaction_cancelled(&conn, &thread_id, &review) {
                let _ = fail_claude_cache_review(
                    &thread_id,
                    &review,
                    "Claude compaction preparation was cancelled. Try again.",
                    &now,
                );
            } else if state == "completed"
                && claude_cache_compaction_succeeded(&conn, &thread_id, &turn_id)
            {
                release_claude_cache_compacted_message(&thread_id, &review, &turn_id, &now);
            } else {
                let error_message = if state == "interrupted" {
                    LOST_CLAUDE_COMPACTION_ERROR
                } else {
                    CLAUDE_COMPACTION_BOUNDARY_ERROR
                };
                let _ = fail_claude_cache_review(&thread_id, &review, error_message, &now);
            }
            return;
        }
        let now = crate::todo::iso_now_ms();
        let _ = fail_claude_cache_review(
            &thread_id,
            &review,
            "Compaction could not be confirmed. The saved message was not sent.",
            &now,
        );
    });
}

fn same_claude_cache_json_field(left: &Value, right: &Value, key: &str) -> bool {
    let left_value = left.get(key);
    let right_value = right.get(key);
    if left_value == right_value {
        return true;
    }
    // JSON numbers can round-trip through SQLite as either an integer or a
    // finite float. Upstream compares JavaScript numbers, where those forms
    // are the same numeric value.
    match (
        left_value.and_then(Value::as_f64),
        right_value.and_then(Value::as_f64),
    ) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

fn same_claude_cache_context(left: &Value, right: &Value) -> bool {
    // A newer local observation does not revoke consent. Changed size or
    // native response evidence can change the expense the user agreed to.
    left.get("nativeSessionId") == right.get("nativeSessionId")
        && same_claude_cache_json_field(left, right, "lifecycleGeneration")
        && left.get("model") == right.get("model")
        && same_claude_cache_json_field(left, right, "contextTokens")
        && left.get("lastResponseAt") == right.get("lastResponseAt")
}

fn claude_cache_compaction_cancelled(conn: &Connection, thread_id: &str, review: &Value) -> bool {
    let Some(since) = review
        .get("compactionResponseEventSequence")
        .and_then(Value::as_i64)
    else {
        return false;
    };
    claude_cache_cancelled_after(conn, thread_id, since)
}

fn claude_cache_cancelled_after(conn: &Connection, thread_id: &str, since: i64) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM orchestration_events
         WHERE stream_id = ?1 AND rowid > ?2
           AND event_type IN (
             'thread.session-stop-requested',
             'thread.turn-interrupt-requested',
             'thread.archived',
             'thread.deleted',
             'thread.conversation-rollback-requested',
             'thread.message-edit-resend-requested'
           )",
        params![thread_id, since],
        |row| row.get::<_, i64>(0),
    )
    .unwrap_or(0)
        > 0
}

fn claude_cache_live_turn(conn: &Connection, thread_id: &str) -> bool {
    if crate::claude_runner::has_running_turn(thread_id) {
        return true;
    }
    conn.query_row(
        "SELECT COUNT(*) FROM projection_turns
         WHERE thread_id = ?1 AND state IN ('pending', 'running')",
        params![thread_id],
        |row| row.get::<_, i64>(0),
    )
    .unwrap_or(0)
        > 0
}

fn claude_cache_live_turn_blocking_saved_send(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
) -> bool {
    if crate::claude_runner::has_running_turn(thread_id) {
        return true;
    }
    // A null-turn row for the saved message is Rust's durable send intent, not
    // foreign provider work. It must not make startup recovery reject the
    // only send it is trying to continue.
    conn.query_row(
        "SELECT COUNT(*) FROM projection_turns
         WHERE thread_id = ?1 AND state IN ('pending', 'running')
           AND NOT (turn_id IS NULL AND pending_message_id = ?2)",
        params![thread_id, message_id],
        |row| row.get::<_, i64>(0),
    )
    .unwrap_or(0)
        > 0
}

fn claude_cache_saved_send_unavailable(conn: &Connection, thread_id: &str, review: &Value) -> bool {
    let message_id = review
        .get("messageId")
        .and_then(Value::as_str)
        .unwrap_or("");
    !claude_cache_source_event_valid(conn, thread_id, review)
        || claude_cache_live_turn_blocking_saved_send(conn, thread_id, message_id)
}

fn claude_cache_thread_unavailable(conn: &Connection, thread_id: &str) -> bool {
    let unavailable: bool = conn
        .query_row(
            "SELECT archived_at IS NOT NULL OR deleted_at IS NOT NULL \
             FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |row| row.get(0),
        )
        .unwrap_or(false);
    unavailable || sidechat_expired(conn, thread_id)
}

fn claude_cache_compaction_busy(conn: &Connection, thread_id: &str) -> bool {
    // Upstream separates a live provider turn (which makes the saved send
    // unavailable) from runtime/background work and pending interactions.
    // Rust does not model background tasks yet, so only the interaction
    // counts remain in this second bucket.
    conn.query_row(
        "SELECT COALESCE(pending_approval_count, 0) + COALESCE(pending_user_input_count, 0)
         FROM projection_threads WHERE thread_id = ?1",
        params![thread_id],
        |row| row.get::<_, i64>(0),
    )
    .unwrap_or(0)
        > 0
}

fn claude_cache_source_event(conn: &Connection, thread_id: &str, review: &Value) -> Option<Value> {
    let sequence = review.get("sourceEventSequence").and_then(Value::as_i64)?;
    let message_id = review
        .get("messageId")
        .and_then(Value::as_str)
        .unwrap_or("");
    conn.query_row(
        "SELECT event_type, payload_json FROM orchestration_events WHERE rowid = ?1",
        params![sequence],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )
    .ok()
    .and_then(|(event_type, raw)| {
        let payload = serde_json::from_str::<Value>(&raw).ok()?;
        (event_type == "thread.turn-start-requested"
            && payload.get("threadId").and_then(Value::as_str) == Some(thread_id)
            && payload.get("messageId").and_then(Value::as_str) == Some(message_id))
        .then_some(payload)
    })
}

fn claude_cache_source_event_valid(conn: &Connection, thread_id: &str, review: &Value) -> bool {
    claude_cache_source_event(conn, thread_id, review).is_some()
}

fn claude_cache_compaction_message_unavailable(
    conn: &Connection,
    thread_id: &str,
    review: &Value,
) -> bool {
    let message_id = review
        .get("messageId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let text: Option<String> = conn
        .query_row(
            "SELECT text FROM projection_thread_messages WHERE thread_id = ?1 AND message_id = ?2",
            params![thread_id, message_id],
            |row| row.get(0),
        )
        .ok();
    let Some(text) = text else {
        return true;
    };
    let trimmed = text.trim_start();
    trimmed == "/compact"
        || trimmed
            .strip_prefix("/compact")
            .is_some_and(|rest| rest.chars().next().is_some_and(char::is_whitespace))
}

fn renew_claude_cache_review_id(review_id: &str) -> String {
    let source_event_id = review_id
        .strip_prefix("claude-cache:")
        .and_then(|rest| rest.split(':').next())
        .filter(|value| !value.is_empty())
        .unwrap_or("unknown");
    format!("claude-cache:{}:{}", source_event_id, uuid_v4())
}

fn repend_claude_cache_review_for_context_change(
    thread_id: &str,
    review: &Value,
    observation: Option<&Value>,
    created_at: &str,
) -> bool {
    let old_review_id = review.get("reviewId").and_then(Value::as_str).unwrap_or("");
    if old_review_id.is_empty() {
        return true;
    }
    let mut next = review.as_object().cloned().unwrap_or_default();
    next.insert(
        "reviewId".into(),
        json!(renew_claude_cache_review_id(old_review_id)),
    );
    if let Some(observation) = observation {
        next.insert("assessment".into(), observation.clone());
    }
    next.insert("status".into(), json!("pending"));
    next.insert(
        "error".into(),
        json!("Claude's context changed. Review it before compacting."),
    );
    next.remove("compactionTurnId");
    next.remove("compactionResponseEventSequence");
    let command = claude_cache_set_server_command(
        thread_id,
        Value::Object(next),
        Some(old_review_id),
        created_at,
    );
    // If another writer won the review race, suppressing this compaction is
    // the safe outcome; the newer review owns any user-visible error.
    let _ = claude_cache_set(&command);
    true
}

fn begin_claude_cache_compaction(
    thread_id: &str,
    original_review: &Value,
    response_event_sequence: i64,
    created_at: &str,
) -> Result<(), WsErr> {
    let review_id = original_review
        .get("reviewId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut compaction_source = None;
    if let Ok(conn) = open_state_rw() {
        let mut cancellation_review = original_review.clone();
        cancellation_review["compactionResponseEventSequence"] = json!(response_event_sequence);
        if claude_cache_compaction_cancelled(&conn, thread_id, &cancellation_review) {
            let _ = fail_claude_cache_review(
                thread_id,
                original_review,
                "Claude compaction preparation was cancelled. Try again.",
                created_at,
            );
            return Ok(());
        }
        let source = claude_cache_source_event(&conn, thread_id, original_review);
        if source.is_none() || claude_cache_live_turn(&conn, thread_id) {
            let _ = fail_claude_cache_review(
                thread_id,
                original_review,
                "The saved message is unavailable or Claude is busy. Nothing was sent.",
                created_at,
            );
            return Ok(());
        }
        if claude_cache_compaction_busy(&conn, thread_id)
            || claude_cache_compaction_message_unavailable(&conn, thread_id, original_review)
        {
            let _ = fail_claude_cache_review(
                thread_id,
                original_review,
                "Native compaction is unavailable or Claude still has active work. The saved message was not sent.",
                created_at,
            );
            return Ok(());
        }
        let observation = claude_cache_observation_for_thread(&conn, thread_id);
        let assessment = original_review
            .get("assessment")
            .cloned()
            .unwrap_or(Value::Null);
        if observation
            .as_ref()
            .is_none_or(|current| !same_claude_cache_context(&assessment, current))
            && repend_claude_cache_review_for_context_change(
                thread_id,
                original_review,
                observation.as_ref(),
                created_at,
            )
        {
            return Ok(());
        }
        compaction_source = source;
    }
    let compaction_turn_id = uuid_v4();
    let mut compacting = original_review.as_object().cloned().unwrap_or_default();
    compacting.insert("status".into(), json!("compacting"));
    compacting.insert("compactionTurnId".into(), json!(compaction_turn_id.clone()));
    compacting.insert(
        "compactionResponseEventSequence".into(),
        json!(response_event_sequence),
    );
    compacting.remove("error");
    let compacting_review = Value::Object(compacting);
    let set_command = claude_cache_set_server_command(
        thread_id,
        compacting_review.clone(),
        Some(&review_id),
        created_at,
    );
    claude_cache_set(&set_command)?;
    if let Ok(conn) = open_state_rw() {
        if claude_cache_compaction_cancelled(&conn, thread_id, &compacting_review) {
            let _ = fail_claude_cache_review(
                thread_id,
                &compacting_review,
                "Claude compaction preparation was cancelled. Try again.",
                created_at,
            );
            return Ok(());
        }
    }
    match start_claude_cache_compaction(thread_id, &compaction_turn_id, compaction_source.as_ref())
    {
        Ok(()) => spawn_claude_cache_compaction_watchdog(
            thread_id.to_string(),
            compacting_review,
            compaction_turn_id,
        ),
        Err(error) => {
            let _ = fail_claude_cache_review(thread_id, &compacting_review, &error.0, created_at);
        }
    }
    Ok(())
}

pub(super) fn claude_cache_followup(
    command: &Map<String, Value>,
    compacted: bool,
) -> Result<Value, WsErr> {
    require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let created_at = s(command, "createdAt").ok_or_else(|| err("missing createdAt"))?;
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    let thread = require_thread(&conn, &thread_id)?;
    let review = claude_cache_review_thread(&conn, &thread_id);
    let command_type = s(command, "type").unwrap_or_default();
    let ok = match (&review, compacted) {
        (Some(r), true) => {
            r.get("reviewId").and_then(Value::as_str)
                == command.get("reviewId").and_then(Value::as_str)
                && matches!(
                    r.get("status").and_then(Value::as_str),
                    Some("compacting") | Some("uncertain")
                )
                && r.get("compactionTurnId").and_then(Value::as_str)
                    == command.get("turnId").and_then(Value::as_str)
                && thread.archived_at.is_none()
                && thread.deleted_at.is_none()
        }
        (Some(r), false) => {
            r.get("reviewId").and_then(Value::as_str)
                == command.get("reviewId").and_then(Value::as_str)
                && r.get("messageId").and_then(Value::as_str)
                    == command.get("messageId").and_then(Value::as_str)
                && matches!(
                    r.get("status").and_then(Value::as_str),
                    Some("pending") | Some("failed")
                )
        }
        _ => false,
    };
    if !ok {
        return Err(err("Command produced no events."));
    }
    let review = review.unwrap();
    if compacted && claude_cache_compaction_cancelled(&conn, &thread_id, &review) {
        // Cancellation revokes compaction consent even when a late compacted
        // completion raced the watchdog. Suppress the release and settle the
        // review failed; the command receipt keeps a replay idempotent.
        let mut failed = review.clone();
        failed["status"] = json!("failed");
        failed["error"] = json!("Claude compaction preparation was cancelled. Try again.");
        let set_ev = out_event(
            "thread.claude-cache-set",
            &thread_id,
            &created_at,
            json!({"threadId": thread_id, "review": failed, "updatedAt": created_at}),
        );
        let seq = commit_events(&conn, &[set_ev], command)?;
        update_projection(
            &conn,
            &thread_id,
            &[
                ("claude_cache_review_json", failed),
                ("updated_at", json!(created_at)),
            ],
        )?;
        return Ok(json!({ "sequence": seq }));
    }
    let mut next_review = review.clone();
    next_review["status"] = json!("responding");
    if !compacted {
        if let Some(obj) = next_review.as_object_mut() {
            obj.remove("error");
        }
    }
    let decision = if compacted {
        json!("continue")
    } else {
        command.get("decision").cloned().unwrap_or(Value::Null)
    };
    if !compacted
        && !matches!(
            decision.as_str(),
            Some("continue") | Some("compact") | Some("cancel")
        )
    {
        return Err(err(
            "claude cache decision must be continue, compact, or cancel",
        ));
    }
    let original_review = review.clone();
    let set_ev = out_event(
        "thread.claude-cache-set",
        &thread_id,
        &created_at,
        json!({"threadId": thread_id, "review": next_review, "updatedAt": created_at}),
    );
    let mut respond_ev = out_event(
        "thread.claude-cache-response-requested",
        &thread_id,
        &created_at,
        json!({
            "threadId": thread_id,
            "review": review,
            "decision": decision,
            "createdAt": created_at,
        }),
    );
    respond_ev.causation_event_id = Some(set_ev.event_id.clone());
    let events = vec![set_ev, respond_ev];
    let seq = commit_events(&conn, &events, command)?;
    update_projection(
        &conn,
        &thread_id,
        &[
            ("claude_cache_review_json", next_review.clone()),
            ("updated_at", json!(created_at)),
        ],
    )?;
    if !compacted && claude_cache_thread_unavailable(&conn, &thread_id) {
        let _ = fail_claude_cache_review(
            &thread_id,
            &original_review,
            "This task is unavailable. The saved message was not sent.",
            &created_at,
        );
        return Ok(json!({ "sequence": seq }));
    }
    if !compacted {
        let review_id = original_review
            .get("reviewId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        match decision.as_str().unwrap_or("") {
            "cancel" => {
                clear_claude_cache_review(&thread_id, &review_id, &created_at)?;
                discard_transient_claude_environment(&thread_id, &original_review);
                discard_claude_cache_held_intent(&thread_id, &original_review);
            }
            "continue" => {
                let _ =
                    retry_claude_cache_send(&thread_id, &original_review, Some(seq), &created_at);
            }
            "compact" => {
                begin_claude_cache_compaction(&thread_id, &original_review, seq, &created_at)?;
            }
            _ => {}
        }
    } else {
        // Upstream consumes this fresh response event through
        // processTurnStartRequestedWithoutLease(source, review, event.sequence):
        // the continuation claims completion context at the response event's own
        // sequence instead of the original turn-start or compact-request sequence.
        let _ = retry_claude_cache_send(&thread_id, &original_review, Some(seq), &created_at);
    }
    let _ = command_type;
    Ok(json!({ "sequence": seq }))
}

fn retry_claude_cache_send(
    thread_id: &str,
    review: &Value,
    response_sequence: Option<i64>,
    created_at: &str,
) -> bool {
    let review_id = review.get("reviewId").and_then(Value::as_str).unwrap_or("");
    let message_id = review
        .get("messageId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if review_id.is_empty() || message_id.is_empty() {
        return false;
    }
    let Ok(conn) = open_state_rw() else {
        return false;
    };
    let Some(current) = claude_cache_review_current(&conn, thread_id, review_id) else {
        return false;
    };
    if current.get("status").and_then(Value::as_str) != Some("responding") {
        return false;
    }
    if claude_cache_thread_unavailable(&conn, thread_id) {
        let _ = fail_claude_cache_review(
            thread_id,
            review,
            "This task is unavailable. The saved message was not sent.",
            created_at,
        );
        return true;
    }
    let completion_event_sequence =
        response_sequence.or_else(|| review.get("sourceEventSequence").and_then(Value::as_i64));
    if matches!(
        claude_cache_held_turn(&conn, thread_id, &message_id),
        Some((Some(_), _))
    ) {
        if let Some(event_sequence) = completion_event_sequence {
            settle_send_completion_context(&conn, event_sequence, true);
        }
        let _ = clear_claude_cache_review(thread_id, review_id, created_at);
        return true;
    }
    let cancellation_fence = review
        .get("compactionResponseEventSequence")
        .and_then(Value::as_i64)
        .or(response_sequence);
    if cancellation_fence.is_some_and(|since| claude_cache_cancelled_after(&conn, thread_id, since))
    {
        let _ = fail_claude_cache_review(
            thread_id,
            review,
            "The saved send was cancelled before delivery.",
            created_at,
        );
        return true;
    }
    if claude_cache_saved_send_unavailable(&conn, thread_id, review) {
        let _ = fail_claude_cache_review(
            thread_id,
            review,
            "The saved message is unavailable or Claude is busy. Nothing was sent.",
            created_at,
        );
        return true;
    }
    let source = claude_cache_source_event(&conn, thread_id, review);
    match start_held_claude_message(
        thread_id,
        &message_id,
        source.as_ref(),
        completion_event_sequence,
    ) {
        Ok(()) => {
            spawn_claude_cache_send_watchdog(
                thread_id.to_string(),
                review.clone(),
                message_id,
                cancellation_fence,
            );
            true
        }
        Err(_) => {
            let _ = fail_claude_cache_review(
                thread_id,
                review,
                "The saved message is unavailable or Claude is busy. Nothing was sent.",
                created_at,
            );
            true
        }
    }
}

/// Startup recovery for the durable cache-review hold. Rust runners bind a
/// turn row before any provider process can receive text, which gives a
/// simpler exactly-once fence than upstream's adapter delivery journal:
/// no bound turn id means the saved message definitely was not sent, while a
/// bound id means it was accepted and the review can clear without resending.
pub fn recover_claude_cache_reviews() -> usize {
    let Ok(conn) = open_state_rw() else {
        return 0;
    };
    if conn.execute_batch("PRAGMA busy_timeout = 5000;").is_err() {
        return 0;
    }
    let rows: Vec<(String, String, Option<String>, Option<String>)> = conn
        .prepare(
            "SELECT thread_id, claude_cache_review_json, archived_at, deleted_at \
             FROM projection_threads \
             WHERE claude_cache_review_json IS NOT NULL \
               AND claude_cache_review_json != 'null'",
        )
        .and_then(|mut statement| {
            let rows = statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })?
                .filter_map(|row| row.ok())
                .collect::<Vec<_>>();
            Ok(rows)
        })
        .unwrap_or_default();
    let mut handled = 0usize;
    for (thread_id, raw_review, archived_at, deleted_at) in rows {
        let Ok(mut review) = serde_json::from_str::<Value>(&raw_review) else {
            continue;
        };
        // The event journal is the authoritative fence when a process died in
        // the narrow gap between committing a cache-review event and applying
        // its projection. Projection rows are only a read model here.
        if let Some(journal_review) = latest_claude_cache_review_journal(&conn, &thread_id) {
            let Some(journal_review) = journal_review else {
                let _ = conn.execute(
                    "UPDATE projection_threads SET claude_cache_review_json = NULL WHERE thread_id = ?1",
                    params![thread_id],
                );
                continue;
            };
            if journal_review != review {
                review = journal_review;
                let raw_journal_review = review.to_string();
                let _ = conn.execute(
                    "UPDATE projection_threads SET claude_cache_review_json = ?2 WHERE thread_id = ?1",
                    params![thread_id, raw_journal_review],
                );
            }
        }
        let status = review.get("status").and_then(Value::as_str).unwrap_or("");
        if !matches!(status, "responding" | "compacting" | "uncertain") {
            continue;
        }
        let review_id = review
            .get("reviewId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if review_id.is_empty() {
            continue;
        }
        let now = crate::todo::iso_now_ms();
        if archived_at.is_some() || deleted_at.is_some() || sidechat_expired(&conn, &thread_id) {
            if fail_claude_cache_review(
                &thread_id,
                &review,
                "This task is unavailable. The saved message was not sent.",
                &now,
            )
            .is_ok()
            {
                discard_claude_cache_held_intent(&thread_id, &review);
                handled += 1;
            }
            continue;
        }
        let response = latest_claude_cache_response(&conn, &thread_id, &review_id);
        let compaction_turn_id = review
            .get("compactionTurnId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let decision = response
            .as_ref()
            .map(|(_, decision)| decision.as_str())
            .unwrap_or(if compaction_turn_id.is_some() {
                "compact"
            } else {
                "continue"
            });
        if decision == "cancel" {
            if clear_claude_cache_review(&thread_id, &review_id, &now).is_ok() {
                discard_transient_claude_environment(&thread_id, &review);
                discard_claude_cache_held_intent(&thread_id, &review);
                handled += 1;
            }
            continue;
        }
        if status == "uncertain" && compaction_turn_id.is_none() {
            // An uncertain held send is only resolved by a bound turn or a
            // cancellation fence. It is never auto-resent: the message may
            // already have reached the provider.
            let message_id = review
                .get("messageId")
                .and_then(Value::as_str)
                .unwrap_or("");
            if matches!(
                claude_cache_held_turn(&conn, &thread_id, message_id),
                Some((Some(_), _))
            ) {
                if let Some((response_sequence, _)) = response.as_ref() {
                    settle_send_completion_context(&conn, *response_sequence, true);
                }
                if clear_claude_cache_review(&thread_id, &review_id, &now).is_ok() {
                    handled += 1;
                }
            } else if response.as_ref().is_some_and(|(sequence, _)| {
                claude_cache_cancelled_after(&conn, &thread_id, *sequence)
            }) {
                crate::claude_runner::cancel_turn(&thread_id);
                if fail_claude_cache_review(
                    &thread_id,
                    &review,
                    "The saved send was cancelled before delivery.",
                    &now,
                )
                .is_ok()
                {
                    discard_claude_cache_held_intent(&thread_id, &review);
                    handled += 1;
                }
            }
            continue;
        }
        // A responding review with a fresh Continue response is the
        // post-compaction continuation: it must re-enter the send path even
        // though the review snapshot retains compactionTurnId for audit/fencing.
        let compaction_in_progress =
            decision == "compact" || (status != "responding" && compaction_turn_id.is_some());
        if compaction_in_progress {
            let Some(turn_id) = compaction_turn_id else {
                let response_sequence = response
                    .as_ref()
                    .map(|(sequence, _)| *sequence)
                    .or_else(|| {
                        review
                            .get("compactionResponseEventSequence")
                            .and_then(Value::as_i64)
                    })
                    .unwrap_or(0);
                if begin_claude_cache_compaction(&thread_id, &review, response_sequence, &now)
                    .is_ok()
                {
                    handled += 1;
                }
                continue;
            };
            let state: Option<String> = conn
                .query_row(
                    "SELECT state FROM projection_turns WHERE thread_id = ?1 AND turn_id = ?2",
                    params![thread_id, turn_id],
                    |row| row.get(0),
                )
                .ok();
            let compaction_cancelled =
                claude_cache_compaction_cancelled(&conn, &thread_id, &review)
                    || response.as_ref().is_some_and(|(sequence, _)| {
                        claude_cache_cancelled_after(&conn, &thread_id, *sequence)
                    });
            if compaction_cancelled {
                if matches!(state.as_deref(), Some("pending") | Some("running")) {
                    crate::claude_runner::cancel_turn(&thread_id);
                }
                if fail_claude_cache_review(
                    &thread_id,
                    &review,
                    "Claude compaction preparation was cancelled. Try again.",
                    &now,
                )
                .is_ok()
                {
                    handled += 1;
                }
                continue;
            }
            match state.as_deref() {
                Some("completed")
                    if claude_cache_compaction_succeeded(&conn, &thread_id, &turn_id) =>
                {
                    if release_claude_cache_compacted_message(&thread_id, &review, &turn_id, &now) {
                        handled += 1;
                    }
                }
                Some("pending") | Some("running") => {
                    if crate::claude_runner::has_running_turn(&thread_id) {
                        spawn_claude_cache_compaction_watchdog(
                            thread_id.clone(),
                            review.clone(),
                            turn_id,
                        );
                        handled += 1;
                    } else if fail_claude_cache_review(
                        &thread_id,
                        &review,
                        LOST_CLAUDE_COMPACTION_ERROR,
                        &now,
                    )
                    .is_ok()
                    {
                        handled += 1;
                    }
                }
                Some("interrupted") | None => {
                    if fail_claude_cache_review(
                        &thread_id,
                        &review,
                        LOST_CLAUDE_COMPACTION_ERROR,
                        &now,
                    )
                    .is_ok()
                    {
                        handled += 1;
                    }
                }
                Some(_) => {
                    if fail_claude_cache_review(
                        &thread_id,
                        &review,
                        CLAUDE_COMPACTION_BOUNDARY_ERROR,
                        &now,
                    )
                    .is_ok()
                    {
                        handled += 1;
                    }
                }
            }
            continue;
        }
        if decision == "continue"
            && retry_claude_cache_send(
                &thread_id,
                &review,
                response.as_ref().map(|(sequence, _)| *sequence),
                &now,
            )
        {
            handled += 1;
        }
    }
    handled
}

#[cfg(test)]
mod claude_cache_review_assessment_tests;

#[cfg(test)]
mod claude_cache_completion_context_tests;
