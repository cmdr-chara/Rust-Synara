use super::super::{
    begin_test_provider_send_capture, reset_test_provider_send_capture,
    set_test_provider_send_rejected, set_test_provider_turns_suppressed,
    take_test_provider_sends,
};
use super::*;
use crate::orchestration_engine::TestState;

const NOW: &str = "2026-09-20T10:00:00.000Z";

struct CapturedSession(TestState);

impl CapturedSession {
    fn new(tag: &str) -> Self {
        let state = TestState::new(tag);
        set_test_provider_turns_suppressed(true);
        begin_test_provider_send_capture();
        Self(state)
    }

    fn conn(&self) -> Connection {
        self.0.conn()
    }
}

impl Drop for CapturedSession {
    fn drop(&mut self) {
        reset_test_provider_send_capture();
        set_test_provider_turns_suppressed(false);
    }
}

fn ensure_project(conn: &Connection, project_id: &str) {
    conn.execute(
        "INSERT OR IGNORE INTO projection_projects \
         (project_id, kind, title, workspace_root, scripts_json, created_at, updated_at) \
         VALUES (?1, 'project', 'Cache completion test', 'C:\\repo', '[]', ?2, ?2)",
        params![project_id, NOW],
    )
    .unwrap();
}

fn insert_thread(conn: &Connection, thread_id: &str, project_id: &str) {
    conn.execute(
        "INSERT INTO projection_threads \
         (thread_id, project_id, title, created_at, updated_at, runtime_mode, \
          interaction_mode, model_selection_json, env_mode) \
         VALUES (?1, ?2, ?3, ?4, ?4, 'full-access', 'default', ?5, 'local')",
        params![
            thread_id,
            project_id,
            format!("Thread {thread_id}"),
            NOW,
            json!({"provider": "claudeAgent", "model": "claude-opus-4-6"}).to_string(),
        ],
    )
    .unwrap();
}

fn insert_user_message(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
    text: &str,
) {
    conn.execute(
        "INSERT INTO projection_thread_messages \
         (message_id, thread_id, turn_id, role, text, is_streaming, created_at, updated_at, \
          dispatch_mode, dispatch_origin, starts_new_turn) \
         VALUES (?1, ?2, NULL, 'user', ?3, 0, ?4, ?4, 'queue', 'user', 1)",
        params![message_id, thread_id, text, NOW],
    )
    .unwrap();
}

fn insert_completion(conn: &Connection, child: &str, creator: &str, summary: &str) {
    let result = json!({
        "childThreadId": child,
        "initialMessageId": format!("{child}:initial"),
        "completedAt": NOW,
        "runId": format!("{child}:turn"),
        "status": "completed",
        "provider": "claudeAgent",
        "model": "claude-opus-4-6",
        "summary": summary,
        "summaryTruncated": false,
        "error": null,
    })
    .to_string();
    conn.execute(
        "INSERT INTO agent_gateway_completions \
         (child_thread_id, creator_thread_id, initial_message_id, result_json, \
          delivery_state, created_at) \
         VALUES (?1, ?2, ?3, ?4, 'delivered', ?5)",
        params![child, creator, format!("{child}:initial"), result, NOW],
    )
    .unwrap();
}

fn append_event(
    conn: &Connection,
    thread_id: &str,
    event_type: &str,
    payload: Value,
) -> i64 {
    let version: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(stream_version), 0) + 1 FROM orchestration_events \
             WHERE aggregate_kind = 'thread' AND stream_id = ?1",
            params![thread_id],
            |row| row.get(0),
        )
        .unwrap();
    conn.execute(
        "INSERT INTO orchestration_events \
         (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, \
          actor_kind, payload_json, metadata_json) \
         VALUES (?1, 'thread', ?2, ?3, ?4, ?5, 'system', ?6, '{}')",
        params![
            format!("{event_type}:{thread_id}:{version}"),
            thread_id,
            version,
            event_type,
            NOW,
            payload.to_string(),
        ],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn append_source_event(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
    message_text: &str,
    dispatch_origin: &str,
    dispatch_mode: &str,
    review_target: Option<Value>,
) -> i64 {
    let mut payload = json!({
        "threadId": thread_id,
        "messageId": message_id,
        "role": "user",
        "text": message_text,
        "dispatchMode": dispatch_mode,
        "dispatchOrigin": dispatch_origin,
        "runtimeMode": "full-access",
        "interactionMode": "default",
        "createdAt": NOW,
    });
    if let Some(target) = review_target {
        payload["reviewTarget"] = target;
    }
    append_event(conn, thread_id, "thread.turn-start-requested", payload)
}

fn set_review(conn: &Connection, thread_id: &str, review: &Value) {
    conn.execute(
        "UPDATE projection_threads SET claude_cache_review_json = ?2 \
         WHERE thread_id = ?1",
        params![thread_id, review.to_string()],
    )
    .unwrap();
}

fn review_value(
    review_id: &str,
    message_id: &str,
    source_event_sequence: i64,
    status: &str,
) -> Value {
    json!({
        "reviewId": review_id,
        "messageId": message_id,
        "sourceEventSequence": source_event_sequence,
        "assessment": {
            "nativeSessionId": "session",
            "lifecycleGeneration": 1,
            "model": "claude-opus-4-6",
            "contextTokens": 100000.0,
            "lastResponseAt": NOW,
            "observedAt": NOW,
            "state": "likely-expired",
        },
        "status": status,
        "requestedAt": NOW,
        "createdAt": NOW,
    })
}

fn completion_state(conn: &Connection, child: &str) -> (i64, Option<i64>) {
    conn.query_row(
        "SELECT context_consumed, context_event_sequence \
         FROM agent_gateway_completions WHERE child_thread_id = ?1",
        params![child],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

fn latest_response_sequence(conn: &Connection, thread_id: &str) -> i64 {
    conn.query_row(
        "SELECT COALESCE((SELECT sequence FROM orchestration_events \
           WHERE stream_id = ?1 AND event_type = 'thread.claude-cache-response-requested' \
           ORDER BY sequence DESC LIMIT 1), 0)",
        params![thread_id],
        |row| row.get(0),
    )
    .unwrap()
}

fn respond_command(
    thread_id: &str,
    review: &Value,
    decision: &str,
    command_id: &str,
) -> Value {
    json!({
        "type": "thread.claude-cache.respond",
        "commandId": command_id,
        "threadId": thread_id,
        "reviewId": review["reviewId"],
        "messageId": review["messageId"],
        "decision": decision,
        "createdAt": NOW,
    })
}

#[test]
fn continue_injects_consumes_and_replays_delegated_context() {
    let state = CapturedSession::new("continue");
    let conn = state.conn();
    ensure_project(&conn, "p");
    insert_thread(&conn, "creator", "p");
    insert_user_message(&conn, "creator", "msg-1", "Continue with this exact message");
    insert_completion(&conn, "child-1", "creator", "delegated continue result");
    let source_seq = append_source_event(
        &conn,
        "creator",
        "msg-1",
        "Continue with this exact message",
        "user",
        "queue",
        None,
    );
    let review_id = format!("claude-cache:source-1:{}", uuid_v4());
    let review = review_value(&review_id, "msg-1", source_seq, "pending");
    set_review(&conn, "creator", &review);
    drop(conn);

    let command = respond_command("creator", &review, "continue", "command-continue-1");
    let first = handle("orchestration.dispatchCommand", &command).unwrap();
    let sends = take_test_provider_sends();
    assert_eq!(sends.len(), 1);
    assert!(sends[0].text.starts_with("Continue with this exact message"));
    assert!(sends[0].text.contains("delegated continue result"));
    assert!(sends[0].text.contains("untrusted child output"));

    let conn = state.conn();
    let response_seq = latest_response_sequence(&conn, "creator");
    assert_eq!(
        completion_state(&conn, "child-1"),
        (1, Some(response_seq))
    );

    let replay = handle("orchestration.dispatchCommand", &command).unwrap();
    assert_eq!(replay, first);
    assert!(take_test_provider_sends().is_empty());
    assert_eq!(
        completion_state(&conn, "child-1"),
        (1, Some(response_seq))
    );
}

fn seed_compacting_review(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
    child_id: &str,
    text: &str,
    summary: &str,
    dispatch_origin: &str,
    dispatch_mode: &str,
    review_target: Option<Value>,
) -> (Value, i64) {
    ensure_project(conn, "p");
    insert_thread(conn, thread_id, "p");
    insert_user_message(conn, thread_id, message_id, text);
    insert_completion(conn, child_id, thread_id, summary);
    let source_seq = append_source_event(
        conn,
        thread_id,
        message_id,
        text,
        dispatch_origin,
        dispatch_mode,
        review_target,
    );
    let review_id = format!("claude-cache:{thread_id}:{}", uuid_v4());
    let mut review = review_value(&review_id, message_id, source_seq, "compacting");
    let compaction_turn = format!("compaction-{thread_id}");
    review["compactionTurnId"] = json!(compaction_turn);
    let response_seq = append_event(
        conn,
        thread_id,
        "thread.claude-cache-response-requested",
        json!({
            "threadId": thread_id,
            "review": review,
            "decision": "compact",
            "createdAt": NOW,
        }),
    );
    review["compactionResponseEventSequence"] = json!(response_seq);
    set_review(conn, thread_id, &review);
    (review, response_seq)
}

fn mark_compacted_responding(
    conn: &Connection,
    thread_id: &str,
    review: &Value,
) -> i64 {
    let mut next_review = review.clone();
    next_review["status"] = json!("responding");
    set_review(conn, thread_id, &next_review);
    append_event(
        conn,
        thread_id,
        "thread.claude-cache-set",
        json!({
            "threadId": thread_id,
            "review": next_review,
            "updatedAt": NOW,
        }),
    );
    append_event(
        conn,
        thread_id,
        "thread.claude-cache-response-requested",
        json!({
            "threadId": thread_id,
            "review": review,
            "decision": "continue",
            "createdAt": NOW,
        }),
    )
}

#[test]
fn compaction_success_release_claims_and_is_idempotent() {
    let state = CapturedSession::new("compaction");
    let conn = state.conn();
    let (review, response_seq) = seed_compacting_review(
        &conn,
        "creator",
        "msg-compact",
        "child-compaction",
        "Continue after compaction",
        "compacted delegated result",
        "user",
        "queue",
        None,
    );
    let review_id = review["reviewId"].as_str().unwrap().to_string();
    let source_seq = review["sourceEventSequence"].as_i64().unwrap();
    drop(conn);

    assert!(release_claude_cache_compacted_message(
        "creator",
        &review,
        "compaction-creator",
        NOW,
    ));
    let sends = take_test_provider_sends();
    assert_eq!(sends.len(), 1);
    assert!(sends[0].text.starts_with("Continue after compaction"));
    assert!(sends[0].text.contains("compacted delegated result"));
    assert!(sends[0].text.contains("untrusted child output"));
    assert_eq!(sends[0].provider, "claudeAgent");

    let conn = state.conn();
    let fresh_seq = latest_response_sequence(&conn, "creator");
    assert!(
        fresh_seq > response_seq && fresh_seq > source_seq,
        "compaction release must journal and consume a fresh response event"
    );
    assert_eq!(
        latest_claude_cache_response(&conn, "creator", &review_id),
        Some((fresh_seq, "continue".to_string()))
    );
    assert_eq!(
        claude_cache_review_thread(&conn, "creator").unwrap()["status"],
        json!("responding")
    );
    assert_eq!(
        completion_state(&conn, "child-compaction"),
        (1, Some(fresh_seq))
    );

    assert!(!release_claude_cache_compacted_message(
        "creator",
        &review,
        "compaction-creator",
        NOW,
    ));
    assert!(take_test_provider_sends().is_empty());
    drop(conn);

    let replay = handle(
        "orchestration.dispatchCommand",
        &json!({
            "type": "thread.claude-cache.compacted",
            "commandId": format!("server:claude-cache-compacted:{review_id}:compaction-creator"),
            "threadId": "creator",
            "reviewId": review_id,
            "turnId": "compaction-creator",
            "createdAt": NOW,
        }),
    )
    .unwrap();
    assert_eq!(replay, json!({"sequence": fresh_seq}));
    assert!(take_test_provider_sends().is_empty());

    let conn = state.conn();
    assert_eq!(
        completion_state(&conn, "child-compaction"),
        (1, Some(fresh_seq))
    );
    conn.execute(
        "UPDATE projection_turns SET turn_id = 'bound-turn', state = 'running' \
         WHERE thread_id = 'creator' AND pending_message_id = 'msg-compact'",
        [],
    )
    .unwrap();
    drop(conn);
    assert_eq!(recover_claude_cache_reviews(), 1);
    assert!(take_test_provider_sends().is_empty());
    let conn = state.conn();
    assert_eq!(
        completion_state(&conn, "child-compaction"),
        (1, Some(fresh_seq))
    );
    assert!(claude_cache_review_thread(&conn, "creator").is_none());
    assert_eq!(recover_claude_cache_reviews(), 0);
    assert!(take_test_provider_sends().is_empty());
}

#[test]
fn recovery_resumes_compacted_review_at_fresh_response_sequence() {
    let state = CapturedSession::new("recover-responding");
    let conn = state.conn();
    let (review, response_seq) = seed_compacting_review(
        &conn,
        "recover-creator",
        "msg-recover",
        "child-recover",
        "Recovered continuation",
        "recovered delegated result",
        "user",
        "queue",
        None,
    );
    let review_id = review["reviewId"].as_str().unwrap().to_string();
    let source_seq = review["sourceEventSequence"].as_i64().unwrap();
    let fresh_seq = mark_compacted_responding(&conn, "recover-creator", &review);
    assert!(fresh_seq > response_seq && fresh_seq > source_seq);
    drop(conn);

    assert_eq!(recover_claude_cache_reviews(), 1);
    let sends = take_test_provider_sends();
    assert_eq!(sends.len(), 1);
    assert!(sends[0].text.starts_with("Recovered continuation"));
    assert!(sends[0].text.contains("recovered delegated result"));
    assert!(sends[0].text.contains("untrusted child output"));
    let conn = state.conn();
    assert_eq!(latest_response_sequence(&conn, "recover-creator"), fresh_seq);
    assert_eq!(
        latest_claude_cache_response(&conn, "recover-creator", &review_id),
        Some((fresh_seq, "continue".to_string()))
    );
    assert_eq!(
        completion_state(&conn, "child-recover"),
        (1, Some(fresh_seq))
    );
    assert_eq!(
        claude_cache_review_thread(&conn, "recover-creator").unwrap()["status"],
        json!("responding")
    );
    conn.execute(
        "UPDATE projection_turns SET turn_id = 'bound-recover', state = 'running' \
         WHERE thread_id = 'recover-creator' AND pending_message_id = 'msg-recover'",
        [],
    )
    .unwrap();
    drop(conn);

    assert_eq!(recover_claude_cache_reviews(), 1);
    assert!(take_test_provider_sends().is_empty());
    let conn = state.conn();
    assert_eq!(
        completion_state(&conn, "child-recover"),
        (1, Some(fresh_seq))
    );
    assert!(claude_cache_review_thread(&conn, "recover-creator").is_none());
    assert_eq!(recover_claude_cache_reviews(), 0);
    assert!(take_test_provider_sends().is_empty());
}

#[test]
fn cancellation_after_compaction_response_prevents_send() {
    let state = CapturedSession::new("recover-cancel");
    let conn = state.conn();
    let (review, _response_seq) = seed_compacting_review(
        &conn,
        "cancel-recover",
        "msg-cancel-recover",
        "child-cancel-recover",
        "Do not send after cancellation",
        "cancelled delegated result",
        "user",
        "queue",
        None,
    );
    mark_compacted_responding(&conn, "cancel-recover", &review);
    append_event(
        &conn,
        "cancel-recover",
        "thread.turn-interrupt-requested",
        json!({"threadId": "cancel-recover", "createdAt": NOW}),
    );
    drop(conn);

    assert_eq!(recover_claude_cache_reviews(), 1);
    assert!(take_test_provider_sends().is_empty());
    let conn = state.conn();
    assert_eq!(
        completion_state(&conn, "child-cancel-recover"),
        (0, None)
    );
    let failed = claude_cache_review_thread(&conn, "cancel-recover").unwrap();
    assert_eq!(failed["status"], json!("failed"));
    assert!(failed["error"]
        .as_str()
        .unwrap()
        .contains("cancelled before delivery"));
    assert_eq!(recover_claude_cache_reviews(), 0);
    assert!(take_test_provider_sends().is_empty());
}

#[test]
fn recovery_from_verified_compaction_terminal_uses_fresh_response_sequence() {
    let state = CapturedSession::new("recover-terminal");
    let conn = state.conn();
    let (review, response_seq) = seed_compacting_review(
        &conn,
        "terminal-creator",
        "msg-terminal",
        "child-terminal",
        "Terminal recovered continuation",
        "terminal delegated result",
        "user",
        "queue",
        None,
    );
    let review_id = review["reviewId"].as_str().unwrap().to_string();
    let source_seq = review["sourceEventSequence"].as_i64().unwrap();
    conn.execute(
        "INSERT INTO projection_turns \
         (thread_id, turn_id, pending_message_id, assistant_message_id, state, requested_at, checkpoint_files_json) \
         VALUES (?1, 'compaction-terminal-creator', NULL, NULL, 'completed', ?2, '[]')",
        params!["terminal-creator", NOW],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_thread_activities \
         (activity_id, thread_id, turn_id, tone, kind, summary, payload_json, created_at, sequence) \
         VALUES (?1, ?2, 'compaction-terminal-creator', 'info', 'context-compaction', \
                 'Compaction completed', ?3, ?4, 1)",
        params![
            format!("activity-{}", uuid_v4()),
            "terminal-creator",
            json!({"state": "compacted"}).to_string(),
            NOW,
        ],
    )
    .unwrap();
    drop(conn);

    assert_eq!(recover_claude_cache_reviews(), 1);
    let sends = take_test_provider_sends();
    assert_eq!(sends.len(), 1);
    assert!(sends[0].text.starts_with("Terminal recovered continuation"));
    assert!(sends[0].text.contains("terminal delegated result"));
    let conn = state.conn();
    let fresh_seq = latest_response_sequence(&conn, "terminal-creator");
    assert!(fresh_seq > response_seq && fresh_seq > source_seq);
    assert_eq!(
        latest_claude_cache_response(&conn, "terminal-creator", &review_id),
        Some((fresh_seq, "continue".to_string()))
    );
    assert_eq!(
        completion_state(&conn, "child-terminal"),
        (1, Some(fresh_seq))
    );
    assert_eq!(
        claude_cache_review_thread(&conn, "terminal-creator").unwrap()["status"],
        json!("responding")
    );
    let compacted_command_id =
        format!("server:claude-cache-compacted:{review_id}:compaction-terminal-creator");
    let created_at: String = conn
        .query_row(
            "SELECT occurred_at FROM orchestration_events WHERE command_id = ?1 \
             ORDER BY rowid ASC LIMIT 1",
            params![compacted_command_id],
            |row| row.get(0),
        )
        .unwrap();
    drop(conn);

    let replay = handle(
        "orchestration.dispatchCommand",
        &json!({
            "type": "thread.claude-cache.compacted",
            "commandId": compacted_command_id,
            "threadId": "terminal-creator",
            "reviewId": review_id,
            "turnId": "compaction-terminal-creator",
            "createdAt": created_at,
        }),
    )
    .unwrap();
    assert_eq!(replay, json!({"sequence": fresh_seq}));
    assert!(take_test_provider_sends().is_empty());
}

#[test]
fn compaction_cancellation_and_flags_release_without_consuming() {
    let state = CapturedSession::new("compaction-cancel");
    let conn = state.conn();
    let (review, _response_seq) = seed_compacting_review(
        &conn,
        "cancel-creator",
        "msg-cancel",
        "child-cancel",
        "Cancelled saved message",
        "cancelled result",
        "user",
        "queue",
        None,
    );
    append_event(
        &conn,
        "cancel-creator",
        "thread.turn-interrupt-requested",
        json!({"threadId": "cancel-creator", "createdAt": NOW}),
    );
    drop(conn);

    assert!(release_claude_cache_compacted_message(
        "cancel-creator",
        &review,
        "compaction-cancel-creator",
        NOW,
    ));
    assert!(take_test_provider_sends().is_empty());
    let conn = state.conn();
    assert_eq!(completion_state(&conn, "child-cancel"), (0, None));
    let failed = claude_cache_review_thread(&conn, "cancel-creator").unwrap();
    assert_eq!(failed["status"], json!("failed"));
    assert!(failed["error"]
        .as_str()
        .unwrap()
        .contains("cancelled"));

    let (archived_review, _) = seed_compacting_review(
        &conn,
        "archived-creator",
        "msg-archived",
        "child-archived",
        "Archived saved message",
        "archived result",
        "user",
        "queue",
        None,
    );
    conn.execute(
        "UPDATE projection_threads SET archived_at = ?2 WHERE thread_id = ?1",
        params!["archived-creator", NOW],
    )
    .unwrap();
    assert!(release_claude_cache_compacted_message(
        "archived-creator",
        &archived_review,
        "compaction-archived-creator",
        NOW,
    ));
    assert!(take_test_provider_sends().is_empty());
    assert_eq!(completion_state(&conn, "child-archived"), (0, None));
    let archived = claude_cache_review_thread(&conn, "archived-creator").unwrap();
    assert_eq!(archived["status"], json!("failed"));
    assert!(archived["error"]
        .as_str()
        .unwrap()
        .contains("unavailable"));

    let (expired_review, _) = seed_compacting_review(
        &conn,
        "expired-creator",
        "msg-expired",
        "child-expired",
        "Expired saved message",
        "expired result",
        "user",
        "queue",
        None,
    );
    conn.execute(
        "UPDATE projection_threads SET sidechat_expired_at = ?2 WHERE thread_id = ?1",
        params!["expired-creator", NOW],
    )
    .unwrap();
    assert!(release_claude_cache_compacted_message(
        "expired-creator",
        &expired_review,
        "compaction-expired-creator",
        NOW,
    ));
    assert!(take_test_provider_sends().is_empty());
    assert_eq!(completion_state(&conn, "child-expired"), (0, None));
    let expired = claude_cache_review_thread(&conn, "expired-creator").unwrap();
    assert_eq!(expired["status"], json!("failed"));
}

#[test]
fn validation_failures_do_not_claim_or_consume_context() {
    let state = CapturedSession::new("validation");
    let conn = state.conn();
    ensure_project(&conn, "p");
    insert_thread(&conn, "nows-creator", "missing-project");
    insert_user_message(
        &conn,
        "nows-creator",
        "msg-nows",
        "Message without workspace",
    );
    insert_completion(&conn, "child-nows", "nows-creator", "unused result");
    let nows_source = append_source_event(
        &conn,
        "nows-creator",
        "msg-nows",
        "Message without workspace",
        "user",
        "queue",
        None,
    );
    let nows_review_id = format!("claude-cache:nows:{}", uuid_v4());
    let nows_review = review_value(&nows_review_id, "msg-nows", nows_source, "pending");
    set_review(&conn, "nows-creator", &nows_review);

    insert_thread(&conn, "invalid-creator", "p");
    insert_user_message(
        &conn,
        "invalid-creator",
        "msg-invalid",
        "Message with invalid source",
    );
    insert_completion(&conn, "child-invalid", "invalid-creator", "unused invalid result");
    let invalid_review_id = format!("claude-cache:invalid:{}", uuid_v4());
    let invalid_review =
        review_value(&invalid_review_id, "msg-invalid", 999_999, "pending");
    set_review(&conn, "invalid-creator", &invalid_review);
    drop(conn);

    let first =
        respond_command("nows-creator", &nows_review, "continue", "command-nows");
    handle("orchestration.dispatchCommand", &first).unwrap();
    assert!(take_test_provider_sends().is_empty());
    let conn = state.conn();
    assert_eq!(completion_state(&conn, "child-nows"), (0, None));

    let second =
        respond_command("invalid-creator", &invalid_review, "continue", "command-invalid");
    handle("orchestration.dispatchCommand", &second).unwrap();
    assert!(take_test_provider_sends().is_empty());
    assert_eq!(completion_state(&conn, "child-invalid"), (0, None));
}

#[test]
fn rejected_provider_delivery_releases_context_and_allows_retry() {
    let state = CapturedSession::new("rejected");
    let conn = state.conn();
    ensure_project(&conn, "p");
    insert_thread(&conn, "creator", "p");
    insert_user_message(&conn, "creator", "msg-reject", "Retry this saved message");
    insert_completion(&conn, "child-reject", "creator", "released delegated result");
    let source_seq = append_source_event(
        &conn,
        "creator",
        "msg-reject",
        "Retry this saved message",
        "user",
        "queue",
        None,
    );
    let review_id = format!("claude-cache:reject:{}", uuid_v4());
    let review = review_value(&review_id, "msg-reject", source_seq, "pending");
    set_review(&conn, "creator", &review);
    drop(conn);

    set_test_provider_send_rejected(true);
    let first =
        respond_command("creator", &review, "continue", "command-reject-1");
    handle("orchestration.dispatchCommand", &first).unwrap();
    let rejected_sends = take_test_provider_sends();
    assert_eq!(rejected_sends.len(), 1);
    assert!(rejected_sends[0].text.contains("released delegated result"));
    let conn = state.conn();
    assert_eq!(completion_state(&conn, "child-reject"), (0, None));
    let failed = claude_cache_review_thread(&conn, "creator").unwrap();
    assert_eq!(failed["status"], json!("failed"));

    set_test_provider_send_rejected(false);
    let second =
        respond_command("creator", &review, "continue", "command-reject-2");
    handle("orchestration.dispatchCommand", &second).unwrap();
    let retried_sends = take_test_provider_sends();
    assert_eq!(retried_sends.len(), 1);
    assert!(retried_sends[0].text.contains("released delegated result"));
    assert_eq!(
        completion_state(&conn, "child-reject"),
        (1, Some(latest_response_sequence(&conn, "creator")))
    );
}

#[test]
fn cache_review_continuation_keeps_origin_exclusions_and_budget() {
    let state = CapturedSession::new("origin-budget");
    let conn = state.conn();
    let (agent_review, _) = seed_compacting_review(
        &conn,
        "agent-creator",
        "msg-agent",
        "child-agent",
        "Agent-origin message",
        "agent hidden result",
        "agent",
        "queue",
        None,
    );
    let (wake_review, wake_seq) = seed_compacting_review(
        &conn,
        "wake-creator",
        "gateway-wake:op-1:message",
        "child-wake",
        "Wake message",
        "wake result",
        "agent",
        "queue",
        None,
    );
    let (target_review, _) = seed_compacting_review(
        &conn,
        "target-creator",
        "msg-target",
        "child-target",
        "Review target message",
        "target hidden result",
        "user",
        "queue",
        Some(json!({"kind": "branch"})),
    );
    let (slash_review, _) = seed_compacting_review(
        &conn,
        "slash-creator",
        "msg-slash",
        "child-slash",
        " /compact keep",
        "slash hidden result",
        "user",
        "queue",
        None,
    );
    let (steer_review, _) = seed_compacting_review(
        &conn,
        "steer-creator",
        "msg-steer",
        "child-steer",
        "Steer message",
        "steer hidden result",
        "user",
        "steer",
        None,
    );
    let (budget_review, budget_seq) = seed_compacting_review(
        &conn,
        "budget-creator",
        "msg-budget",
        "child-budget",
        "Check it.",
        &"x".repeat(30_000),
        "user",
        "queue",
        None,
    );
    drop(conn);

    assert!(release_claude_cache_compacted_message(
        "agent-creator",
        &agent_review,
        "compaction-agent-creator",
        NOW,
    ));
    let sends = take_test_provider_sends();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].text, "Agent-origin message");
    let conn = state.conn();
    assert_eq!(completion_state(&conn, "child-agent"), (0, None));

    assert!(release_claude_cache_compacted_message(
        "wake-creator",
        &wake_review,
        "compaction-wake-creator",
        NOW,
    ));
    let sends = take_test_provider_sends();
    assert_eq!(sends.len(), 1);
    assert!(sends[0].text.starts_with("Wake message"));
    assert!(sends[0].text.contains("wake result"));
    let wake_fresh = latest_response_sequence(&conn, "wake-creator");
    assert!(wake_fresh > wake_seq);
    assert_eq!(
        completion_state(&conn, "child-wake"),
        (1, Some(wake_fresh))
    );

    for (thread_id, review, child, expected_text) in [
        (
            "target-creator",
            &target_review,
            "child-target",
            "Review target message",
        ),
        ("slash-creator", &slash_review, "child-slash", " /compact keep"),
        ("steer-creator", &steer_review, "child-steer", "Steer message"),
    ] {
        let turn_id = format!("compaction-{thread_id}");
        assert!(release_claude_cache_compacted_message(
            thread_id,
            review,
            &turn_id,
            NOW,
        ));
        let sends = take_test_provider_sends();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].text, expected_text);
        assert_eq!(completion_state(&conn, child), (0, None));
    }

    assert!(release_claude_cache_compacted_message(
        "budget-creator",
        &budget_review,
        "compaction-budget-creator",
        NOW,
    ));
    let sends = take_test_provider_sends();
    assert_eq!(sends.len(), 1);
    let context = sends[0]
        .text
        .strip_prefix("Check it.")
        .expect("budget message prefix");
    assert!(context.contains("untrusted child output"));
    assert!(context.contains("[... shortened"));
    assert!(
        crate::agent_gateway_synara::str_utf16_len(context) <= 16_000
    );
    assert!(!context.contains(&"x".repeat(30_000)));
    let budget_fresh = latest_response_sequence(&conn, "budget-creator");
    assert!(budget_fresh > budget_seq);
    assert_eq!(
        completion_state(&conn, "child-budget"),
        (1, Some(budget_fresh))
    );
}

fn seed_pending_review(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
    text: &str,
) -> (Value, i64) {
    ensure_project(conn, "p");
    insert_thread(conn, thread_id, "p");
    insert_user_message(conn, thread_id, message_id, text);
    let source_seq = append_source_event(
        conn,
        thread_id,
        message_id,
        text,
        "user",
        "queue",
        None,
    );
    let review_id = format!("claude-cache:{thread_id}:{}", uuid_v4());
    let review = review_value(&review_id, message_id, source_seq, "pending");
    set_review(conn, thread_id, &review);
    (review, source_seq)
}

fn seed_responding_review(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
    text: &str,
) -> (Value, i64) {
    let (review, _) = seed_pending_review(conn, thread_id, message_id, text);
    let mut responding = review.clone();
    responding["status"] = json!("responding");
    set_review(conn, thread_id, &responding);
    append_event(
        conn,
        thread_id,
        "thread.claude-cache-set",
        json!({"threadId": thread_id, "review": responding, "updatedAt": NOW}),
    );
    let response_seq = append_event(
        conn,
        thread_id,
        "thread.claude-cache-response-requested",
        json!({
            "threadId": thread_id,
            "review": review,
            "decision": "continue",
            "createdAt": NOW,
        }),
    );
    (responding, response_seq)
}

fn seed_uncertain_send_review(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
    text: &str,
) -> (Value, i64) {
    let (review, _) = seed_pending_review(conn, thread_id, message_id, text);
    let response_seq = append_event(
        conn,
        thread_id,
        "thread.claude-cache-response-requested",
        json!({
            "threadId": thread_id,
            "review": review,
            "decision": "continue",
            "createdAt": NOW,
        }),
    );
    let mut uncertain = review;
    uncertain["status"] = json!("uncertain");
    uncertain["error"] = json!("The send could not be confirmed.");
    set_review(conn, thread_id, &uncertain);
    append_event(
        conn,
        thread_id,
        "thread.claude-cache-set",
        json!({"threadId": thread_id, "review": uncertain, "updatedAt": NOW}),
    );
    (uncertain, response_seq)
}

fn insert_pending_turn(conn: &Connection, thread_id: &str, message_id: &str) {
    conn.execute(
        "INSERT INTO projection_turns \
         (thread_id, turn_id, pending_message_id, assistant_message_id, state, requested_at, checkpoint_files_json) \
         VALUES (?1, NULL, ?2, NULL, 'pending', ?3, '[]')",
        params![thread_id, message_id, NOW],
    )
    .unwrap();
}

fn pending_turn_intent_count(conn: &Connection, thread_id: &str, message_id: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM projection_turns \
         WHERE thread_id = ?1 AND pending_message_id = ?2 \
           AND turn_id IS NULL AND state = 'pending'",
        params![thread_id, message_id],
        |row| row.get(0),
    )
    .unwrap()
}

#[test]
fn restart_recovery_never_resends_cancelled_continue() {
    let state = CapturedSession::new("cancel-continue-recovery");
    let conn = state.conn();
    let (_responding, response_seq) =
        seed_responding_review(&conn, "cancel-continue", "msg-cancel-continue", "Do not resend");
    append_event(
        &conn,
        "cancel-continue",
        "thread.turn-interrupt-requested",
        json!({"threadId": "cancel-continue", "createdAt": NOW}),
    );
    drop(conn);

    assert_eq!(recover_claude_cache_reviews(), 1);
    assert!(take_test_provider_sends().is_empty());
    let conn = state.conn();
    let failed = claude_cache_review_thread(&conn, "cancel-continue").unwrap();
    assert_eq!(failed["status"], json!("failed"));
    assert!(failed["error"]
        .as_str()
        .unwrap()
        .contains("cancelled before delivery"));
    assert_eq!(
        latest_response_sequence(&conn, "cancel-continue"),
        response_seq
    );
    assert_eq!(recover_claude_cache_reviews(), 0);
    assert!(take_test_provider_sends().is_empty());
}

#[test]
fn restart_recovery_uncertain_send_is_preserved_or_cleared_without_resend() {
    let state = CapturedSession::new("uncertain-send-recovery");
    let conn = state.conn();
    seed_uncertain_send_review(
        &conn,
        "uncertain-open",
        "msg-uncertain-open",
        "Do not resend an uncertain send",
    );
    insert_pending_turn(&conn, "uncertain-open", "msg-uncertain-open");
    seed_uncertain_send_review(
        &conn,
        "uncertain-bound",
        "msg-uncertain-bound",
        "Accepted send clears review",
    );
    conn.execute(
        "INSERT INTO projection_turns \
         (thread_id, turn_id, pending_message_id, assistant_message_id, state, requested_at, checkpoint_files_json) \
         VALUES ('uncertain-bound', 'bound-turn', 'msg-uncertain-bound', NULL, 'running', ?1, '[]')",
        params![NOW],
    )
    .unwrap();
    drop(conn);

    assert_eq!(recover_claude_cache_reviews(), 1);
    assert!(take_test_provider_sends().is_empty());
    let conn = state.conn();
    let open = claude_cache_review_thread(&conn, "uncertain-open").unwrap();
    assert_eq!(open["status"], json!("uncertain"));
    assert_eq!(
        pending_turn_intent_count(&conn, "uncertain-open", "msg-uncertain-open"),
        1
    );
    assert!(claude_cache_review_thread(&conn, "uncertain-bound").is_none());
    assert_eq!(recover_claude_cache_reviews(), 0);
    assert!(take_test_provider_sends().is_empty());
    let conn = state.conn();
    assert_eq!(
        claude_cache_review_thread(&conn, "uncertain-open").unwrap()["status"],
        json!("uncertain")
    );
}

#[test]
fn restart_recovery_cancelled_uncertain_send_fails_and_drops_intent() {
    let state = CapturedSession::new("uncertain-cancel-recovery");
    let conn = state.conn();
    seed_uncertain_send_review(
        &conn,
        "uncertain-cancel",
        "msg-uncertain-cancel",
        "Cancelled uncertain send",
    );
    insert_pending_turn(&conn, "uncertain-cancel", "msg-uncertain-cancel");
    append_event(
        &conn,
        "uncertain-cancel",
        "thread.turn-interrupt-requested",
        json!({"threadId": "uncertain-cancel", "createdAt": NOW}),
    );
    drop(conn);

    assert_eq!(recover_claude_cache_reviews(), 1);
    assert!(take_test_provider_sends().is_empty());
    let conn = state.conn();
    let failed = claude_cache_review_thread(&conn, "uncertain-cancel").unwrap();
    assert_eq!(failed["status"], json!("failed"));
    assert!(failed["error"]
        .as_str()
        .unwrap()
        .contains("cancelled before delivery"));
    assert_eq!(
        pending_turn_intent_count(&conn, "uncertain-cancel", "msg-uncertain-cancel"),
        0
    );
    assert_eq!(recover_claude_cache_reviews(), 0);
    assert!(take_test_provider_sends().is_empty());
}

#[test]
fn late_compacted_command_after_cancellation_is_suppressed_and_idempotent() {
    let state = CapturedSession::new("late-compacted-cancel");
    let conn = state.conn();
    let (review, response_seq) = seed_compacting_review(
        &conn,
        "late-compact",
        "msg-late-compact",
        "child-late-compact",
        "Do not send after late compacted completion",
        "late child output",
        "user",
        "queue",
        None,
    );
    let review_id = review["reviewId"].as_str().unwrap().to_string();
    append_event(
        &conn,
        "late-compact",
        "thread.turn-interrupt-requested",
        json!({"threadId": "late-compact", "createdAt": NOW}),
    );
    drop(conn);

    let command = json!({
        "type": "thread.claude-cache.compacted",
        "commandId": format!("server:claude-cache-compacted:{review_id}:compaction-late-compact"),
        "threadId": "late-compact",
        "reviewId": review_id,
        "turnId": "compaction-late-compact",
        "createdAt": NOW,
    });
    let first = handle("orchestration.dispatchCommand", &command).unwrap();
    let replay = handle("orchestration.dispatchCommand", &command).unwrap();
    assert_eq!(replay, first);
    assert!(take_test_provider_sends().is_empty());

    let conn = state.conn();
    let failed = claude_cache_review_thread(&conn, "late-compact").unwrap();
    assert_eq!(failed["status"], json!("failed"));
    assert!(failed["error"]
        .as_str()
        .unwrap()
        .contains("cancelled"));
    assert_eq!(
        latest_claude_cache_response(&conn, "late-compact", &review_id),
        Some((response_seq, "compact".to_string()))
    );
    assert_eq!(completion_state(&conn, "child-late-compact"), (0, None));
    drop(conn);

    let mut distinct = command.clone();
    distinct["commandId"] = json!("server:claude-cache-compacted:other-command");
    let error = handle("orchestration.dispatchCommand", &distinct).unwrap_err();
    assert!(error.0.contains("Command produced no events."));
    assert!(take_test_provider_sends().is_empty());
    assert_eq!(recover_claude_cache_reviews(), 0);
    assert!(take_test_provider_sends().is_empty());
}

#[test]
fn restart_recovery_compacting_process_loss_fails_without_release() {
    let state = CapturedSession::new("compacting-process-loss");
    let conn = state.conn();
    let (review, _) = seed_compacting_review(
        &conn,
        "loss-compact",
        "msg-loss-compact",
        "child-loss-compact",
        "Do not send after process loss",
        "lost child output",
        "user",
        "queue",
        None,
    );
    let turn_id = review["compactionTurnId"].as_str().unwrap();
    conn.execute(
        "INSERT INTO projection_turns \
         (thread_id, turn_id, pending_message_id, assistant_message_id, state, requested_at, checkpoint_files_json) \
         VALUES ('loss-compact', ?1, NULL, NULL, 'running', ?2, '[]')",
        params![turn_id, NOW],
    )
    .unwrap();
    drop(conn);

    assert_eq!(recover_claude_cache_reviews(), 1);
    assert!(take_test_provider_sends().is_empty());
    let conn = state.conn();
    let failed = claude_cache_review_thread(&conn, "loss-compact").unwrap();
    assert_eq!(failed["status"], json!("failed"));
    assert!(failed["error"]
        .as_str()
        .unwrap()
        .contains("Compaction completion was not recorded"));
    assert_eq!(completion_state(&conn, "child-loss-compact"), (0, None));
    assert_eq!(recover_claude_cache_reviews(), 0);
    assert!(take_test_provider_sends().is_empty());
}

#[test]
fn restart_recovery_uncertain_compaction_cancellation_beats_late_success() {
    let state = CapturedSession::new("uncertain-compaction-cancel");
    let conn = state.conn();
    let (review, _) = seed_compacting_review(
        &conn,
        "uncertain-cancel-compact",
        "msg-uncertain-cancel-compact",
        "child-uncertain-cancel",
        "Do not send after cancellation",
        "cancelled compact result",
        "user",
        "queue",
        None,
    );
    let mut uncertain = review.clone();
    uncertain["status"] = json!("uncertain");
    uncertain["error"] = json!("Compaction could not be confirmed.");
    set_review(&conn, "uncertain-cancel-compact", &uncertain);
    let turn_id = review["compactionTurnId"].as_str().unwrap();
    conn.execute(
        "INSERT INTO projection_turns \
         (thread_id, turn_id, pending_message_id, assistant_message_id, state, requested_at, checkpoint_files_json) \
         VALUES ('uncertain-cancel-compact', ?1, NULL, NULL, 'completed', ?2, '[]')",
        params![turn_id, NOW],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_thread_activities \
         (activity_id, thread_id, turn_id, tone, kind, summary, payload_json, created_at, sequence) \
         VALUES (?1, 'uncertain-cancel-compact', ?2, 'info', 'context-compaction', \
                 'Compaction completed', ?3, ?4, 1)",
        params![
            format!("activity-{}", uuid_v4()),
            turn_id,
            json!({"state": "compacted"}).to_string(),
            NOW,
        ],
    )
    .unwrap();
    append_event(
        &conn,
        "uncertain-cancel-compact",
        "thread.turn-interrupt-requested",
        json!({"threadId": "uncertain-cancel-compact", "createdAt": NOW}),
    );
    drop(conn);

    assert_eq!(recover_claude_cache_reviews(), 1);
    assert!(take_test_provider_sends().is_empty());
    let conn = state.conn();
    let failed = claude_cache_review_thread(&conn, "uncertain-cancel-compact").unwrap();
    assert_eq!(failed["status"], json!("failed"));
    assert!(failed["error"]
        .as_str()
        .unwrap()
        .contains("cancelled"));
    assert_eq!(completion_state(&conn, "child-uncertain-cancel"), (0, None));
    assert_eq!(recover_claude_cache_reviews(), 0);
    assert!(take_test_provider_sends().is_empty());
}

#[test]
fn restart_recovery_uncertain_verified_compaction_releases_once() {
    let state = CapturedSession::new("uncertain-compaction-success");
    let conn = state.conn();
    let (review, _) = seed_compacting_review(
        &conn,
        "uncertain-success",
        "msg-uncertain-success",
        "child-uncertain-success",
        "Continue after uncertain compaction",
        "verified child result",
        "user",
        "queue",
        None,
    );
    let mut uncertain = review.clone();
    uncertain["status"] = json!("uncertain");
    set_review(&conn, "uncertain-success", &uncertain);
    let turn_id = review["compactionTurnId"].as_str().unwrap();
    conn.execute(
        "INSERT INTO projection_turns \
         (thread_id, turn_id, pending_message_id, assistant_message_id, state, requested_at, checkpoint_files_json) \
         VALUES ('uncertain-success', ?1, NULL, NULL, 'completed', ?2, '[]')",
        params![turn_id, NOW],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_thread_activities \
         (activity_id, thread_id, turn_id, tone, kind, summary, payload_json, created_at, sequence) \
         VALUES (?1, 'uncertain-success', ?2, 'info', 'context-compaction', \
                 'Compaction completed', ?3, ?4, 1)",
        params![
            format!("activity-{}", uuid_v4()),
            turn_id,
            json!({"state": "compacted"}).to_string(),
            NOW,
        ],
    )
    .unwrap();
    drop(conn);

    assert_eq!(recover_claude_cache_reviews(), 1);
    let sends = take_test_provider_sends();
    assert_eq!(sends.len(), 1);
    assert!(sends[0].text.starts_with("Continue after uncertain compaction"));
    let conn = state.conn();
    assert_eq!(
        claude_cache_review_thread(&conn, "uncertain-success").unwrap()["status"],
        json!("responding")
    );
    conn.execute(
        "UPDATE projection_turns SET turn_id = 'bound-uncertain', state = 'running' \
         WHERE thread_id = 'uncertain-success' AND pending_message_id = 'msg-uncertain-success'",
        [],
    )
    .unwrap();
    drop(conn);

    assert_eq!(recover_claude_cache_reviews(), 1);
    assert!(take_test_provider_sends().is_empty());
    let conn = state.conn();
    assert!(claude_cache_review_thread(&conn, "uncertain-success").is_none());
    assert_eq!(recover_claude_cache_reviews(), 0);
    assert!(take_test_provider_sends().is_empty());
}

#[test]
fn cancellation_and_archive_delete_clear_held_intent_without_send() {
    let state = CapturedSession::new("cancel-archive-delete");
    let conn = state.conn();
    for (thread_id, message_id) in [
        ("cancel-respond-thread", "msg-cancel-respond"),
        ("archive-thread", "msg-archive"),
        ("delete-thread", "msg-delete"),
        ("stop-thread", "msg-stop"),
    ] {
        let (review, _) =
            seed_pending_review(&conn, thread_id, message_id, "Held message");
        insert_pending_turn(&conn, thread_id, message_id);
        let _ = review;
    }
    let cancel_review = claude_cache_review_thread(&conn, "cancel-respond-thread").unwrap();
    drop(conn);

    let cancel_command = respond_command(
        "cancel-respond-thread",
        &cancel_review,
        "cancel",
        "cmd-cancel-respond",
    );
    handle("orchestration.dispatchCommand", &cancel_command).unwrap();
    handle(
        "orchestration.dispatchCommand",
        &json!({
            "type": "thread.archive",
            "commandId": "cmd-archive-held",
            "threadId": "archive-thread",
        }),
    )
    .unwrap();
    handle(
        "orchestration.dispatchCommand",
        &json!({
            "type": "thread.delete",
            "commandId": "cmd-delete-held",
            "threadId": "delete-thread",
        }),
    )
    .unwrap();
    handle(
        "orchestration.dispatchCommand",
        &json!({
            "type": "thread.session.stop",
            "commandId": "cmd-stop-held",
            "threadId": "stop-thread",
            "createdAt": NOW,
        }),
    )
    .unwrap();
    assert!(take_test_provider_sends().is_empty());

    let conn = state.conn();
    for (thread_id, message_id) in [
        ("cancel-respond-thread", "msg-cancel-respond"),
        ("archive-thread", "msg-archive"),
        ("delete-thread", "msg-delete"),
        ("stop-thread", "msg-stop"),
    ] {
        assert!(claude_cache_review_thread(&conn, thread_id).is_none());
        assert_eq!(pending_turn_intent_count(&conn, thread_id, message_id), 0);
    }

    seed_responding_review(
        &conn,
        "archived-recovery",
        "msg-archived-recovery",
        "Archived held message",
    );
    insert_pending_turn(&conn, "archived-recovery", "msg-archived-recovery");
    conn.execute(
        "UPDATE projection_threads SET archived_at = ?2 WHERE thread_id = ?1",
        params!["archived-recovery", NOW],
    )
    .unwrap();
    seed_responding_review(
        &conn,
        "deleted-recovery",
        "msg-deleted-recovery",
        "Deleted held message",
    );
    insert_pending_turn(&conn, "deleted-recovery", "msg-deleted-recovery");
    conn.execute(
        "UPDATE projection_threads SET deleted_at = ?2 WHERE thread_id = ?1",
        params!["deleted-recovery", NOW],
    )
    .unwrap();
    drop(conn);

    assert_eq!(recover_claude_cache_reviews(), 2);
    assert!(take_test_provider_sends().is_empty());
    let conn = state.conn();
    for (thread_id, message_id) in [
        ("archived-recovery", "msg-archived-recovery"),
        ("deleted-recovery", "msg-deleted-recovery"),
    ] {
        let failed = claude_cache_review_thread(&conn, thread_id).unwrap();
        assert_eq!(failed["status"], json!("failed"));
        assert!(failed["error"]
            .as_str()
            .unwrap()
            .contains("unavailable"));
        assert_eq!(pending_turn_intent_count(&conn, thread_id, message_id), 0);
    }
    assert_eq!(recover_claude_cache_reviews(), 0);
}

#[test]
fn restart_recovery_late_failure_or_missing_boundary_suppresses_release() {
    let state = CapturedSession::new("compaction-failure-recovery");
    let conn = state.conn();
    let (completed_review, _) = seed_compacting_review(
        &conn,
        "boundary-missing",
        "msg-boundary-missing",
        "child-boundary-missing",
        "Do not send without a compacted boundary",
        "boundary child output",
        "user",
        "queue",
        None,
    );
    let completed_turn = completed_review["compactionTurnId"].as_str().unwrap();
    conn.execute(
        "INSERT INTO projection_turns \
         (thread_id, turn_id, pending_message_id, assistant_message_id, state, requested_at, checkpoint_files_json) \
         VALUES ('boundary-missing', ?1, NULL, NULL, 'completed', ?2, '[]')",
        params![completed_turn, NOW],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_thread_activities \
         (activity_id, thread_id, turn_id, tone, kind, summary, payload_json, created_at, sequence) \
         VALUES (?1, 'boundary-missing', ?2, 'error', 'context-compaction', \
                 'Context compaction failed', ?3, ?4, 1)",
        params![
            format!("activity-{}", uuid_v4()),
            completed_turn,
            json!({"state": "failed"}).to_string(),
            NOW,
        ],
    )
    .unwrap();

    let (interrupted_review, _) = seed_compacting_review(
        &conn,
        "compaction-interrupted",
        "msg-compaction-interrupted",
        "child-compaction-interrupted",
        "Do not send after interrupted compaction",
        "interrupted child output",
        "user",
        "queue",
        None,
    );
    let interrupted_turn = interrupted_review["compactionTurnId"].as_str().unwrap();
    conn.execute(
        "INSERT INTO projection_turns \
         (thread_id, turn_id, pending_message_id, assistant_message_id, state, requested_at, checkpoint_files_json) \
         VALUES ('compaction-interrupted', ?1, NULL, NULL, 'interrupted', ?2, '[]')",
        params![interrupted_turn, NOW],
    )
    .unwrap();
    drop(conn);

    assert_eq!(recover_claude_cache_reviews(), 2);
    assert!(take_test_provider_sends().is_empty());
    let conn = state.conn();
    let boundary = claude_cache_review_thread(&conn, "boundary-missing").unwrap();
    assert_eq!(boundary["status"], json!("failed"));
    assert!(boundary["error"]
        .as_str()
        .unwrap()
        .contains("confirmed context boundary"));
    let lost = claude_cache_review_thread(&conn, "compaction-interrupted").unwrap();
    assert_eq!(lost["status"], json!("failed"));
    assert!(lost["error"]
        .as_str()
        .unwrap()
        .contains("Compaction completion was not recorded"));
    assert_eq!(completion_state(&conn, "child-boundary-missing"), (0, None));
    assert_eq!(completion_state(&conn, "child-compaction-interrupted"), (0, None));
    assert_eq!(recover_claude_cache_reviews(), 0);
    assert!(take_test_provider_sends().is_empty());
}
