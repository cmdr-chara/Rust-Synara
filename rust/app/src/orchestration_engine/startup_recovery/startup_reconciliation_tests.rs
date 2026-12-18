use super::super::{payload_after_persisted_upcast, replay_projection_event_with_command};
use super::*;

const NOW: &str = "2026-06-14T10:00:00.000Z";

fn recovery_fixture() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(include_str!("../../../gate/schema.sql"))
        .unwrap();
    conn.execute(
        "INSERT INTO projection_threads \
         (thread_id, project_id, title, created_at, updated_at, runtime_mode) \
         VALUES ('t', 'p', 'Thread', '2026-01-01T00:00:00.000Z', \
                 '2026-01-01T00:00:00.000Z', 'approval-required')",
        [],
    )
    .unwrap();
    conn
}

fn recovery_event_rows(
    conn: &Connection,
) -> Vec<(String, String, String, String, i64, String, String)> {
    let mut stmt = conn
        .prepare(
            "SELECT event_type, command_id, payload_json, metadata_json, sequence, \
                    occurred_at, stream_id \
             FROM orchestration_events ORDER BY sequence",
        )
        .unwrap();
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })
        .unwrap();
    rows.map(Result::unwrap).collect()
}

fn replay_event_rows(
    conn: &Connection,
    rows: &[(String, String, String, String, i64, String, String)],
) {
    for (event_type, command_id, payload_json, metadata_json, sequence, occurred_at, stream_id) in
        rows
    {
        let parsed: Value = serde_json::from_str(payload_json).unwrap();
        let payload = payload_after_persisted_upcast(event_type, &parsed, metadata_json);
        replay_projection_event_with_command(
            conn,
            event_type,
            stream_id,
            &payload,
            *sequence,
            occurred_at,
            Some(command_id.as_str()),
        )
        .unwrap();
    }
}

#[test]
fn reconciles_pending_interactions_and_turn_state_in_order_and_replays() {
    let conn = recovery_fixture();
    conn.execute(
        "INSERT INTO projection_turns \
         (thread_id, turn_id, state, requested_at, started_at, checkpoint_files_json) \
         VALUES ('t', 'turn-1', 'running', '2026-06-13T09:00:00.000Z', \
                 '2026-06-13T09:00:00.000Z', '[]')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_thread_sessions \
         (thread_id, status, provider_name, active_turn_id, last_error, updated_at, runtime_mode) \
         VALUES ('t', 'running', 'grok', 'turn-1', NULL, \
                 '2026-06-13T09:00:00.000Z', 'approval-required')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_thread_messages \
         (message_id, thread_id, turn_id, role, text, is_streaming, created_at, \
          updated_at, attachments_json, source, sequence) \
         VALUES ('m', 't', 'turn-1', 'assistant', 'partial answer', 1, \
                 '2026-06-13T09:00:01.000Z', '2026-06-13T09:00:01.000Z', '[]', 'native', 1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_pending_interactions \
         (interaction_kind, request_id, thread_id, turn_id, lifecycle_generation, \
          status, created_at, resolved_at) \
         VALUES \
           ('approval', 'approval-1', 't', 'turn-1', 'gen-a', 'pending', \
            '2026-06-13T09:00:01.000Z', NULL), \
           ('userInput', 'input-1', 't', 'turn-1', NULL, 'uncertain', \
            '2026-06-13T09:00:02.000Z', NULL), \
           ('approval', 'resolved-1', 't', 'turn-1', NULL, 'confirmed', \
            '2026-06-13T08:00:00.000Z', '2026-06-13T08:30:00.000Z')",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE projection_threads \
         SET pending_approval_count = 2, pending_user_input_count = 1 WHERE thread_id = 't'",
        [],
    )
    .unwrap();

    let threads = recover_orphaned_turns_at(&conn, NOW);
    assert_eq!(threads, vec!["t".to_string()]);

    let events = recovery_event_rows(&conn);
    let kinds: Vec<&str> = events.iter().map(|event| event.0.as_str()).collect();
    assert_eq!(
        kinds,
        vec![
            "thread.message-sent",
            "thread.activity-appended",
            "thread.activity-appended",
            "thread.session-set",
        ]
    );
    assert_eq!(
        events[0].1,
        format!("restart-reconcile-message:t:m:{NOW}")
    );
    assert_eq!(
        events[1].1,
        format!("restart-reconcile:t:approval:approval-1:{NOW}")
    );
    assert_eq!(
        events[2].1,
        format!("restart-reconcile:t:user-input:input-1:{NOW}")
    );
    assert_eq!(events[3].1, format!("restart-reconcile:t:{NOW}"));

    let approval_event: Value = serde_json::from_str(&events[1].2).unwrap();
    let activity = &approval_event["activity"];
    assert_eq!(activity["id"], json!(events[1].1));
    assert_eq!(activity["tone"], json!("error"));
    assert_eq!(
        activity["kind"],
        json!("provider.approval.respond.failed")
    );
    assert_eq!(
        activity["summary"],
        json!("Provider approval response failed")
    );
    assert_eq!(activity["turnId"], Value::Null);
    assert_eq!(activity["payload"]["requestId"], json!("approval-1"));
    assert_eq!(
        activity["payload"]["lifecycleGeneration"],
        json!("gen-a")
    );
    assert_eq!(
        activity["payload"]["detail"],
        json!(
            "Stale pending approval request: approval-1. Provider callback state does \
             not survive app restarts or recovered sessions. Restart the turn to continue."
        )
    );
    let approval_meta: Value = serde_json::from_str(&events[1].3).unwrap();
    assert_eq!(approval_meta["requestId"], json!("approval-1"));

    let input_event: Value = serde_json::from_str(&events[2].2).unwrap();
    let input_activity = &input_event["activity"];
    assert_eq!(
        input_activity["kind"],
        json!("provider.user-input.respond.failed")
    );
    assert_eq!(
        input_activity["summary"],
        json!("Provider user input response failed")
    );
    assert!(input_activity["payload"].get("lifecycleGeneration").is_none());
    assert_eq!(
        input_activity["payload"]["detail"],
        json!(
            "Stale pending user-input request: input-1. Provider callback state does \
             not survive app restarts or recovered sessions. Restart the turn to continue."
        )
    );

    let session_event: Value = serde_json::from_str(&events[3].2).unwrap();
    assert_eq!(session_event["threadId"], json!("t"));
    assert_eq!(session_event["session"]["status"], json!("interrupted"));
    assert_eq!(session_event["session"]["providerName"], json!("grok"));
    assert_eq!(
        session_event["session"]["runtimeMode"],
        json!("approval-required")
    );
    assert_eq!(session_event["session"]["activeTurnId"], Value::Null);
    assert_eq!(session_event["session"]["lastError"], Value::Null);
    assert_eq!(session_event["session"]["updatedAt"], json!(NOW));

    for (index, event) in events.iter().enumerate() {
        let (status, result_sequence): (String, i64) = conn
            .query_row(
                "SELECT status, result_sequence FROM orchestration_command_receipts \
                 WHERE command_id = ?1",
                params![event.1],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "accepted");
        assert_eq!(result_sequence, event.4, "event {index}");
    }

    let pending_state = |request_id: &str| -> (String, Option<String>) {
        conn.query_row(
            "SELECT status, resolved_at FROM projection_pending_interactions \
             WHERE thread_id = 't' AND request_id = ?1 \
               AND interaction_kind = CASE WHEN ?1 = 'input-1' THEN 'userInput' ELSE 'approval' END",
            params![request_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    };
    assert_eq!(pending_state("approval-1"), ("confirmed".into(), Some(NOW.into())));
    assert_eq!(pending_state("input-1"), ("confirmed".into(), Some(NOW.into())));
    assert_eq!(
        pending_state("resolved-1"),
        (
            "confirmed".into(),
            Some("2026-06-13T08:30:00.000Z".into())
        )
    );
    let (approvals, inputs): (i64, i64) = conn
        .query_row(
            "SELECT pending_approval_count, pending_user_input_count \
             FROM projection_threads WHERE thread_id = 't'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((approvals, inputs), (0, 0));

    let (turn_state, completed_at): (String, Option<String>) = conn
        .query_row(
            "SELECT state, completed_at FROM projection_turns \
             WHERE thread_id = 't' AND turn_id = 'turn-1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(turn_state, "interrupted");
    assert_eq!(completed_at, Some(NOW.to_string()));
    let (session_status, active_turn, last_error, updated_at): (
        String,
        Option<String>,
        Option<String>,
        String,
    ) = conn
        .query_row(
            "SELECT status, active_turn_id, last_error, updated_at \
             FROM projection_thread_sessions WHERE thread_id = 't'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(session_status, "interrupted");
    assert_eq!(active_turn, None);
    assert_eq!(last_error, None);
    assert_eq!(updated_at, NOW);
    let thread_updated_at: String = conn
        .query_row(
            "SELECT updated_at FROM projection_threads WHERE thread_id = 't'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(thread_updated_at, NOW);
    let activity_kinds: Vec<String> = conn
        .prepare(
            "SELECT kind FROM projection_thread_activities \
             WHERE thread_id = 't' ORDER BY sequence",
        )
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        activity_kinds,
        vec![
            "provider.approval.respond.failed".to_string(),
            "provider.user-input.respond.failed".to_string(),
        ]
    );
    let (text, streaming): (String, i64) = conn
        .query_row(
            "SELECT text, is_streaming FROM projection_thread_messages \
             WHERE thread_id = 't' AND message_id = 'm'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(text, "partial answer");
    assert_eq!(streaming, 0);

    // A second run at the same startup timestamp is a no-op.
    assert!(recover_orphaned_turns_at(&conn, NOW).is_empty());
    assert_eq!(recovery_event_rows(&conn).len(), events.len());

    // Replaying the stored journal reproduces the settled projections.
    conn.execute_batch(
        "DELETE FROM projection_thread_activities; \
         DELETE FROM message_text_chunks WHERE thread_id = 't'; \
         DELETE FROM message_text_segments WHERE thread_id = 't';",
    )
    .unwrap();
    conn.execute(
        "UPDATE projection_pending_interactions \
         SET status = CASE request_id \
               WHEN 'approval-1' THEN 'pending' \
               WHEN 'input-1' THEN 'uncertain' \
               ELSE 'confirmed' END, \
             resolved_at = CASE request_id \
               WHEN 'resolved-1' THEN '2026-06-13T08:30:00.000Z' \
               ELSE NULL END \
         WHERE thread_id = 't'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE projection_threads \
         SET pending_approval_count = 2, pending_user_input_count = 1, \
             updated_at = '2026-01-01T00:00:00.000Z' \
         WHERE thread_id = 't'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE projection_turns \
         SET state = 'running', completed_at = NULL \
         WHERE thread_id = 't' AND turn_id = 'turn-1'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE projection_thread_sessions \
         SET status = 'running', active_turn_id = 'turn-1', last_error = NULL, \
             updated_at = '2026-06-13T09:00:00.000Z' \
         WHERE thread_id = 't'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE projection_thread_messages \
         SET text = '', is_streaming = 1, text_event_sequence = 0, sequence = NULL \
         WHERE thread_id = 't' AND message_id = 'm'",
        [],
    )
    .unwrap();

    replay_event_rows(&conn, &events);

    assert_eq!(pending_state("approval-1"), ("confirmed".into(), Some(NOW.into())));
    assert_eq!(pending_state("input-1"), ("confirmed".into(), Some(NOW.into())));
    let (approvals, inputs): (i64, i64) = conn
        .query_row(
            "SELECT pending_approval_count, pending_user_input_count \
             FROM projection_threads WHERE thread_id = 't'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((approvals, inputs), (0, 0));
    let (turn_state, completed_at): (String, Option<String>) = conn
        .query_row(
            "SELECT state, completed_at FROM projection_turns \
             WHERE thread_id = 't' AND turn_id = 'turn-1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(turn_state, "interrupted");
    assert_eq!(completed_at, Some(NOW.to_string()));
    let (session_status, active_turn, last_error): (
        String,
        Option<String>,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT status, active_turn_id, last_error \
             FROM projection_thread_sessions WHERE thread_id = 't'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(session_status, "interrupted");
    assert_eq!(active_turn, None);
    assert_eq!(last_error, None);
    let (text, streaming): (String, i64) = conn
        .query_row(
            "SELECT text, is_streaming FROM projection_thread_messages \
             WHERE thread_id = 't' AND message_id = 'm'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(text, "partial answer");
    assert_eq!(streaming, 0);
    let replayed_activity_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM projection_thread_activities WHERE thread_id = 't'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(replayed_activity_count, 2);
}

#[test]
fn reconciles_dangling_active_turn_preserving_terminal_error_status() {
    let conn = recovery_fixture();
    conn.execute(
        "INSERT INTO projection_turns \
         (thread_id, turn_id, state, requested_at, started_at, completed_at, checkpoint_files_json) \
         VALUES ('t', 'failed-turn', 'error', '2026-06-13T09:00:00.000Z', \
                 '2026-06-13T09:00:00.000Z', '2026-06-13T09:00:05.000Z', '[]')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_thread_sessions \
         (thread_id, status, provider_name, active_turn_id, last_error, updated_at, runtime_mode) \
         VALUES ('t', 'error', 'grok', 'failed-turn', 'runtime exploded', \
                 '2026-06-13T09:00:05.000Z', 'approval-required')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_pending_interactions \
         (interaction_kind, request_id, thread_id, turn_id, lifecycle_generation, \
          status, created_at) \
         VALUES ('approval', 'approval-after-error', 't', 'failed-turn', NULL, \
                 'pending', '2026-06-13T09:00:01.000Z')",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE projection_threads SET pending_approval_count = 1 WHERE thread_id = 't'",
        [],
    )
    .unwrap();

    let threads = recover_orphaned_turns_at(&conn, NOW);
    assert!(threads.is_empty());

    let events = recovery_event_rows(&conn);
    let kinds: Vec<&str> = events.iter().map(|event| event.0.as_str()).collect();
    assert_eq!(
        kinds,
        vec!["thread.activity-appended", "thread.session-set"]
    );
    assert_eq!(
        events[0].1,
        format!("restart-reconcile:t:approval:approval-after-error:{NOW}")
    );
    assert_eq!(
        events[1].1,
        format!("restart-reconcile-active-turn:t:{NOW}")
    );
    let session_event: Value = serde_json::from_str(&events[1].2).unwrap();
    assert_eq!(session_event["session"]["status"], json!("error"));
    assert_eq!(session_event["session"]["providerName"], json!("grok"));
    assert_eq!(
        session_event["session"]["runtimeMode"],
        json!("approval-required")
    );
    assert_eq!(session_event["session"]["activeTurnId"], Value::Null);
    assert_eq!(
        session_event["session"]["lastError"],
        json!("runtime exploded")
    );

    let (status, active_turn, last_error): (String, Option<String>, Option<String>) = conn
        .query_row(
            "SELECT status, active_turn_id, last_error \
             FROM projection_thread_sessions WHERE thread_id = 't'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(status, "error");
    assert_eq!(active_turn, None);
    assert_eq!(last_error.as_deref(), Some("runtime exploded"));
    let (turn_state, completed_at): (String, Option<String>) = conn
        .query_row(
            "SELECT state, completed_at FROM projection_turns \
             WHERE thread_id = 't' AND turn_id = 'failed-turn'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(turn_state, "error");
    assert_eq!(completed_at.as_deref(), Some("2026-06-13T09:00:05.000Z"));
    let pending_status: String = conn
        .query_row(
            "SELECT status FROM projection_pending_interactions \
             WHERE thread_id = 't' AND request_id = 'approval-after-error'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pending_status, "confirmed");
}

#[test]
fn preserves_queued_pending_turn_while_closing_open_bound_turns() {
    let conn = recovery_fixture();
    conn.execute(
        "INSERT INTO projection_turns \
         (thread_id, turn_id, pending_message_id, state, requested_at, \
          completed_at, checkpoint_files_json) \
         VALUES \
           ('t', NULL, 'queued-msg', 'pending', '2026-01-01T00:00:00.000Z', \
            NULL, '[]'), \
           ('t', 'turn-open', 'bound-msg', 'pending', '2026-01-01T00:00:01.000Z', \
            NULL, '[]')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_thread_sessions \
         (thread_id, status, provider_name, active_turn_id, updated_at, runtime_mode) \
         VALUES ('t', 'interrupted', 'grok', NULL, \
                 '2026-06-13T09:00:00.000Z', 'approval-required')",
        [],
    )
    .unwrap();

    let threads = recover_orphaned_turns_at(&conn, NOW);
    assert_eq!(threads, vec!["t".to_string()]);
    let events = recovery_event_rows(&conn);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, "thread.session-set");
    assert_eq!(events[0].1, format!("restart-reconcile:t:{NOW}"));

    let (queued_state, queued_message, queued_completed): (
        String,
        Option<String>,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT state, pending_message_id, completed_at FROM projection_turns \
             WHERE thread_id = 't' AND turn_id IS NULL",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(queued_state, "pending");
    assert_eq!(queued_message.as_deref(), Some("queued-msg"));
    assert_eq!(queued_completed, None);
    let (bound_state, bound_completed): (String, Option<String>) = conn
        .query_row(
            "SELECT state, completed_at FROM projection_turns \
             WHERE thread_id = 't' AND turn_id = 'turn-open'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(bound_state, "interrupted");
    assert_eq!(bound_completed, Some(NOW.to_string()));
}

#[test]
fn settles_pending_interactions_on_clean_thread_without_session_event() {
    let conn = recovery_fixture();
    conn.execute(
        "INSERT INTO projection_thread_sessions \
         (thread_id, status, provider_name, active_turn_id, updated_at, runtime_mode) \
         VALUES ('t', 'ready', 'grok', NULL, \
                 '2026-06-13T09:00:00.000Z', 'approval-required')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_turns \
         (thread_id, turn_id, state, requested_at, completed_at, checkpoint_files_json) \
         VALUES ('t', 'turn-done', 'completed', '2026-06-13T09:00:00.000Z', \
                 '2026-06-13T09:00:05.000Z', '[]')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_pending_interactions \
         (interaction_kind, request_id, thread_id, lifecycle_generation, status, created_at) \
         VALUES ('userInput', 'req-retryable', 't', NULL, 'retryable', \
                 '2026-06-13T09:00:01.000Z')",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE projection_threads SET pending_user_input_count = 1 WHERE thread_id = 't'",
        [],
    )
    .unwrap();

    let threads = recover_orphaned_turns_at(&conn, NOW);
    assert!(threads.is_empty());
    let events = recovery_event_rows(&conn);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, "thread.activity-appended");
    assert_eq!(
        events[0].1,
        format!("restart-reconcile:t:user-input:req-retryable:{NOW}")
    );
    let (status, resolved_at): (String, Option<String>) = conn
        .query_row(
            "SELECT status, resolved_at FROM projection_pending_interactions \
             WHERE thread_id = 't' AND request_id = 'req-retryable'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "confirmed");
    assert_eq!(resolved_at, Some(NOW.to_string()));
}
