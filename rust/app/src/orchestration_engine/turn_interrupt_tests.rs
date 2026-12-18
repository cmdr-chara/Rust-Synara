use super::*;

fn interrupt_test_conn() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE projection_thread_sessions (
           thread_id TEXT PRIMARY KEY,
           active_turn_id TEXT
         );",
    )
    .unwrap();
    conn
}

#[test]
fn turn_targeted_interrupt_cancels_only_the_matching_active_turn() {
    let conn = interrupt_test_conn();
    conn.execute(
        "INSERT INTO projection_thread_sessions (thread_id, active_turn_id) VALUES ('t', 'turn-live')",
        [],
    )
    .unwrap();
    assert!(should_cancel_active_turn(&conn, "t", Some("turn-live")));
    assert!(!should_cancel_active_turn(&conn, "t", Some("turn-stale")));
}

#[test]
fn thread_level_interrupt_without_turn_id_still_cancels_active_turn() {
    let conn = interrupt_test_conn();
    conn.execute(
        "INSERT INTO projection_thread_sessions (thread_id, active_turn_id) VALUES ('t', 'turn-live')",
        [],
    )
    .unwrap();
    assert!(should_cancel_active_turn(&conn, "t", None));
    assert!(should_cancel_active_turn(&conn, "missing-thread", None));
}

#[test]
fn turn_targeted_interrupt_is_noop_when_no_active_turn_matches() {
    let conn = interrupt_test_conn();
    conn.execute(
        "INSERT INTO projection_thread_sessions (thread_id, active_turn_id) VALUES ('t', NULL), ('empty', '')",
        [],
    )
    .unwrap();
    assert!(!should_cancel_active_turn(&conn, "t", Some("turn-1")));
    assert!(!should_cancel_active_turn(&conn, "empty", Some("turn-1")));
    assert!(!should_cancel_active_turn(
        &conn,
        "missing-thread",
        Some("turn-1")
    ));
}

fn goal_interrupt_conn(goal: Option<&str>, paused_at: Option<&str>) -> Connection {
    goal_interrupt_conn_with(goal, paused_at, None, None, None)
}

fn goal_interrupt_conn_with(
    goal: Option<&str>,
    paused_at: Option<&str>,
    recovery: Option<&str>,
    source: Option<&str>,
    active_turn_id: Option<&str>,
) -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE projection_threads (
           thread_id TEXT PRIMARY KEY,
           goal TEXT,
           goal_paused_at TEXT,
           usage_limit_recovery_json TEXT,
           usage_limit_recovery_source_json TEXT
         );
         CREATE TABLE projection_thread_sessions (
           thread_id TEXT PRIMARY KEY,
           active_turn_id TEXT
         );",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_threads (thread_id, goal, goal_paused_at, \
           usage_limit_recovery_json, usage_limit_recovery_source_json) \
         VALUES ('t', ?1, ?2, ?3, ?4)",
        params![goal, paused_at, recovery, source],
    )
    .unwrap();
    if let Some(active) = active_turn_id {
        conn.execute(
            "INSERT INTO projection_thread_sessions (thread_id, active_turn_id) VALUES ('t', ?1)",
            params![active],
        )
        .unwrap();
    }
    conn
}

fn pause_for(conn: &Connection, command_id: &str, turn_id: Option<&str>) -> bool {
    turn_interrupt_goal_pause_at(conn, "t", command_id, turn_id)
        .unwrap()
        .is_some()
}

#[test]
fn mate_delegation_stop_prefix_is_recognized_with_turn_bound_target() {
    let exact = "mates:exact-turn-stop:t:turn-1:1";
    assert!(is_mate_delegation_stop_command(exact));
    assert!(is_exact_mate_delegation_turn_stop(exact, Some("turn-1")));
    assert!(!is_exact_mate_delegation_turn_stop(exact, None));
    assert!(!is_mate_delegation_stop_command("mates:stop-all:t:1"));
}

#[test]
fn mate_delegation_stop_suppresses_goal_pause() {
    let conn = goal_interrupt_conn(Some("Ship it"), None);
    assert_eq!(
        turn_interrupt_goal_pause_at(
            &conn,
            "t",
            "mates:exact-turn-stop:t:turn-1:1",
            Some("turn-1"),
        )
        .unwrap(),
        None
    );
    assert!(pause_for(&conn, "mates:cancel-delegation:t:1", None));
}

#[test]
fn ordinary_interrupt_pauses_only_an_unpaused_active_goal() {
    let paused = goal_interrupt_conn(Some("Ship it"), Some("2026-01-01T00:00:00.000Z"));
    assert_eq!(
        turn_interrupt_goal_pause_at(&paused, "t", "ordinary-command", None).unwrap(),
        None
    );
    let empty = goal_interrupt_conn(Some("  "), None);
    assert_eq!(
        turn_interrupt_goal_pause_at(&empty, "t", "ordinary-command", None).unwrap(),
        None
    );
}

#[test]
fn targeted_interrupt_pauses_when_no_recovery_or_admitted_source() {
    let conn = goal_interrupt_conn_with(Some("Ship it"), None, None, None, Some("turn-live"));
    assert!(pause_for(&conn, "stop-active", Some("turn-live")));
    assert!(pause_for(&conn, "stop-stale", Some("turn-other")));
}

#[test]
fn waiting_recovery_suppresses_pause_only_for_matching_target() {
    let conn = goal_interrupt_conn_with(
        Some("Ship it"),
        None,
        Some(r#"{"id":"r1","state":"waiting","turnId":"turn-limit"}"#),
        None,
        None,
    );
    assert!(pause_for(&conn, "stop-limit", Some("turn-limit")));
    assert!(!pause_for(&conn, "stop-other", Some("turn-other")));
    assert!(pause_for(&conn, "stop-untargeted", None));
}

#[test]
fn resuming_recovery_uses_resumed_turn_target() {
    let conn = goal_interrupt_conn_with(
        Some("Ship it"),
        None,
        Some(
            r#"{"id":"r1","state":"resuming","turnId":"turn-limit","resumedTurnId":"turn-resumed"}"#,
        ),
        None,
        None,
    );
    assert!(pause_for(&conn, "stop-resumed", Some("turn-resumed")));
    assert!(!pause_for(&conn, "stop-limit", Some("turn-limit")));
    assert!(!pause_for(&conn, "stop-other", Some("turn-other")));
}

#[test]
fn resuming_recovery_without_resumed_turn_is_different_target() {
    let conn = goal_interrupt_conn_with(
        Some("Ship it"),
        None,
        Some(r#"{"id":"r1","state":"resuming","turnId":"turn-limit"}"#),
        None,
        None,
    );
    assert!(!pause_for(&conn, "stop-any", Some("turn-limit")));
    assert!(pause_for(&conn, "stop-untargeted", None));
}

#[test]
fn admitted_source_suppresses_pause_only_for_matching_target() {
    let conn = goal_interrupt_conn_with(
        Some("Ship it"),
        None,
        None,
        Some(r#"{"turnId":"pending:1","bindingKey":"admission","admissionSequence":1}"#),
        Some("turn-live"),
    );
    assert!(pause_for(&conn, "stop-source", Some("pending:1")));
    assert!(pause_for(&conn, "stop-active", Some("turn-live")));
    assert!(!pause_for(&conn, "stop-other", Some("turn-other")));
    assert!(pause_for(&conn, "stop-untargeted", None));
}

#[test]
fn source_without_admission_sequence_does_not_suppress_pause() {
    let conn = goal_interrupt_conn_with(
        Some("Ship it"),
        None,
        None,
        Some(r#"{"turnId":"turn-source","bindingKey":"native"}"#),
        Some("turn-live"),
    );
    assert!(pause_for(&conn, "stop-other", Some("turn-other")));
}

fn rollout_cleanup_conn() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE projection_thread_messages (
           thread_id TEXT NOT NULL,
           message_id TEXT NOT NULL,
           role TEXT NOT NULL,
           created_at TEXT,
           attachments_json TEXT,
           text_event_sequence INTEGER,
           PRIMARY KEY (thread_id, message_id)
         );
         CREATE TABLE message_text_chunks (thread_id TEXT, message_id TEXT);
         CREATE TABLE message_text_segments (thread_id TEXT, message_id TEXT);
         CREATE TABLE projection_turns (thread_id TEXT, turn_id TEXT, requested_at TEXT);
         CREATE TABLE projection_thread_activities (thread_id TEXT, turn_id TEXT);
         CREATE TABLE projection_thread_proposed_plans (
           thread_id TEXT, turn_id TEXT, implemented_at TEXT
         );
         CREATE TABLE projection_pending_interactions (
           thread_id TEXT, turn_id TEXT, status TEXT, interaction_kind TEXT
         );
         CREATE TABLE projection_threads (
           thread_id TEXT PRIMARY KEY,
           deleted_at TEXT,
           latest_turn_id TEXT,
           latest_user_message_at TEXT,
           latest_human_message_at TEXT,
           has_actionable_proposed_plan INTEGER,
           pending_approval_count INTEGER,
           pending_user_input_count INTEGER,
           updated_at TEXT
         );",
    )
    .unwrap();
    crate::attachments_http::ensure_managed_schema(&conn);
    conn
}

fn insert_cleanup_test_blob(conn: &Connection, id: &str, thread: &str, state: &str) {
    conn.execute(
        "INSERT INTO managed_attachment_blobs (
           attachment_id, owner_thread_id, owner_kind, owner_id, kind,
           original_name, mime_type, reserved_bytes, relative_path, state,
           created_at, updated_at
         ) VALUES (?1,?2,'local-loopback','local-loopback','file',
           'a.txt','text/plain',1,?3,?4,'created','updated')",
        params![id, thread, format!("objects/00/{id}.txt"), state],
    )
    .unwrap();
}

fn cleanup_test_state(conn: &Connection, id: &str) -> (String, Option<String>) {
    conn.query_row(
        "SELECT state, (SELECT reason FROM managed_attachment_cleanup_jobs \
         WHERE attachment_id = managed_attachment_blobs.attachment_id) \
         FROM managed_attachment_blobs WHERE attachment_id=?1",
        params![id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

#[test]
fn conversation_rollback_prunes_only_unreferenced_claimed_attachments() {
    let conn = rollout_cleanup_conn();
    conn.execute(
        "INSERT INTO projection_threads (thread_id) VALUES ('t')",
        [],
    )
    .unwrap();
    let insert_message = |message_id: &str, role: &str, created_at: &str, attachments: Value| {
        conn.execute(
            "INSERT INTO projection_thread_messages \
             (thread_id, message_id, role, created_at, attachments_json) \
             VALUES ('t', ?1, ?2, ?3, ?4)",
            params![message_id, role, created_at, attachments.to_string()],
        )
        .unwrap();
    };
    insert_message(
        "m1",
        "user",
        "2026-01-01T00:00:01.000Z",
        json!([
            {"type":"file","id":"att_v2_keep"},
            {"type":"image","id":"legacy-keep"},
            {"type":"assistant-selection","id":"att_v2_selection"}
        ]),
    );
    insert_message(
        "m2",
        "user",
        "2026-01-01T00:00:02.000Z",
        json!([{"type":"file","id":"att_v2_prune"}]),
    );
    insert_message(
        "m3",
        "assistant",
        "2026-01-01T00:00:03.000Z",
        json!([{"type":"image","id":"att_v2_prune2"}]),
    );
    for (id, thread, state) in [
        ("att_v2_keep", "t", "claimed"),
        ("att_v2_selection", "t", "claimed"),
        ("att_v2_prune", "t", "claimed"),
        ("att_v2_prune2", "t", "claimed"),
        ("att_v2_staged", "t", "staged"),
        ("att_v2_other", "other", "claimed"),
    ] {
        insert_cleanup_test_blob(&conn, id, thread, state);
    }
    apply_conversation_rollback_projection(
        &conn,
        "t",
        "m2",
        &[],
        7,
        "2026-01-01T02:00:00.000Z",
        true,
    )
    .unwrap();

    let remaining: Vec<String> = {
        let mut statement = conn
            .prepare("SELECT message_id FROM projection_thread_messages WHERE thread_id='t'")
            .unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(remaining, vec!["m1"]);
    assert_eq!(
        collect_retained_managed_attachment_ids(&conn, "t"),
        vec!["att_v2_keep".to_string()]
    );
    assert_eq!(
        cleanup_test_state(&conn, "att_v2_keep"),
        ("claimed".into(), None)
    );
    assert_eq!(
        cleanup_test_state(&conn, "att_v2_prune"),
        ("deleting".into(), Some("projection-pruned".into()))
    );
    assert_eq!(
        cleanup_test_state(&conn, "att_v2_prune2"),
        ("deleting".into(), Some("projection-pruned".into()))
    );
    assert_eq!(
        cleanup_test_state(&conn, "att_v2_selection"),
        ("deleting".into(), Some("projection-pruned".into()))
    );
    assert_eq!(
        cleanup_test_state(&conn, "att_v2_staged"),
        ("staged".into(), None)
    );
    assert_eq!(
        cleanup_test_state(&conn, "att_v2_other"),
        ("claimed".into(), None)
    );
    let requested_at: String = conn
        .query_row(
            "SELECT delete_requested_at FROM managed_attachment_blobs \
             WHERE attachment_id='att_v2_prune'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(requested_at, "2026-01-01T02:00:00.000Z");
}

#[test]
fn rollback_and_replay_respect_skip_attachment_prune() {
    let conn = rollout_cleanup_conn();
    conn.execute(
        "INSERT INTO projection_thread_messages \
         (thread_id, message_id, role, created_at, attachments_json) \
         VALUES ('t','m1','user','2026-01-01T00:00:01.000Z','[]'), \
                ('t','m2','user','2026-01-01T00:00:02.000Z',?1)",
        params![json!([{"type":"file","id":"att_v2_prune"}]).to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_threads (thread_id) VALUES ('t')",
        [],
    )
    .unwrap();
    insert_cleanup_test_blob(&conn, "att_v2_prune", "t", "claimed");
    apply_conversation_rollback_projection(
        &conn,
        "t",
        "m2",
        &[],
        2,
        "2026-01-01T02:00:00.000Z",
        false,
    )
    .unwrap();
    assert_eq!(
        cleanup_test_state(&conn, "att_v2_prune"),
        ("claimed".into(), None)
    );

    let replay_conn = rollout_cleanup_conn();
    replay_conn
        .execute(
            "INSERT INTO projection_thread_messages \
             (thread_id, message_id, role, created_at, attachments_json) \
             VALUES ('t','m1','user','2026-01-01T00:00:01.000Z','[]'), \
                    ('t','m2','user','2026-01-01T00:00:02.000Z',?1)",
            params![json!([{"type":"file","id":"att_v2_prune"}]).to_string()],
        )
        .unwrap();
    replay_conn
        .execute(
            "INSERT INTO projection_threads (thread_id) VALUES ('t')",
            [],
        )
        .unwrap();
    insert_cleanup_test_blob(&replay_conn, "att_v2_prune", "t", "claimed");
    replay_projection_event(
        &replay_conn,
        "thread.conversation-rolled-back",
        "t",
        &json!({
            "threadId": "t",
            "messageId": "m2",
            "numTurns": 1,
            "removedTurnIds": [],
            "skipAttachmentPrune": true
        }),
        3,
        "2026-01-01T02:00:00.000Z",
    )
    .unwrap();
    assert_eq!(
        cleanup_test_state(&replay_conn, "att_v2_prune"),
        ("claimed".into(), None)
    );

    let prune_conn = rollout_cleanup_conn();
    prune_conn
        .execute(
            "INSERT INTO projection_thread_messages \
             (thread_id, message_id, role, created_at, attachments_json) \
             VALUES ('t','m1','user','2026-01-01T00:00:01.000Z','[]'), \
                    ('t','m2','user','2026-01-01T00:00:02.000Z',?1)",
            params![json!([{"type":"file","id":"att_v2_prune"}]).to_string()],
        )
        .unwrap();
    prune_conn
        .execute(
            "INSERT INTO projection_threads (thread_id) VALUES ('t')",
            [],
        )
        .unwrap();
    insert_cleanup_test_blob(&prune_conn, "att_v2_prune", "t", "claimed");
    replay_projection_event(
        &prune_conn,
        "thread.conversation-rolled-back",
        "t",
        &json!({
            "threadId": "t",
            "messageId": "m2",
            "numTurns": 1,
            "removedTurnIds": []
        }),
        4,
        "2026-01-01T02:00:00.000Z",
    )
    .unwrap();
    assert_eq!(
        cleanup_test_state(&prune_conn, "att_v2_prune"),
        ("deleting".into(), Some("projection-pruned".into()))
    );
}

#[test]
fn replay_thread_deleted_marks_thread_attachments_for_cleanup() {
    let conn = rollout_cleanup_conn();
    conn.execute(
        "INSERT INTO projection_threads (thread_id) VALUES ('t1')",
        [],
    )
    .unwrap();
    insert_cleanup_test_blob(&conn, "att_v2_claimed", "t1", "claimed");
    insert_cleanup_test_blob(&conn, "att_v2_deleted", "t1", "deleted");
    insert_cleanup_test_blob(&conn, "att_v2_other", "t2", "claimed");
    replay_projection_event(
        &conn,
        "thread.deleted",
        "t1",
        &json!({"threadId": "t1", "deletedAt": "2026-01-01T01:00:00.000Z"}),
        5,
        "2026-01-01T02:00:00.000Z",
    )
    .unwrap();
    assert_eq!(
        cleanup_test_state(&conn, "att_v2_claimed"),
        ("deleting".into(), Some("thread-deleted".into()))
    );
    let requested_at: String = conn
        .query_row(
            "SELECT delete_requested_at FROM managed_attachment_blobs \
             WHERE attachment_id='att_v2_claimed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(requested_at, "2026-01-01T02:00:00.000Z");
    assert_eq!(
        cleanup_test_state(&conn, "att_v2_deleted"),
        ("deleted".into(), None)
    );
    assert_eq!(
        cleanup_test_state(&conn, "att_v2_other"),
        ("claimed".into(), None)
    );
    let deleted_at: String = conn
        .query_row(
            "SELECT deleted_at FROM projection_threads WHERE thread_id='t1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(deleted_at, "2026-01-01T01:00:00.000Z");
}

#[test]
fn usage_limit_interrupt_rejects_foreign_recovery_episode() {
    let recovery = json!({"id":"r1","state":"waiting","turnId":"turn-limit"});
    assert_eq!(
        plan_usage_limit_interrupt(
            &recovery,
            "other-episode",
            Some("Ship it"),
            None,
            "2026-01-01T00:00:00.000Z",
        ),
        UsageLimitInterruptPlan::Noop
    );
}

#[test]
fn usage_limit_interrupt_waiting_recovery_cancels_owner_without_stop() {
    let recovery = json!({"id":"r1","state":"waiting","turnId":"turn-limit"});
    match plan_usage_limit_interrupt(&recovery, "r1", None, None, "2026-01-01T00:00:00.000Z") {
        UsageLimitInterruptPlan::Cancel {
            patch,
            stop_turn_id,
        } => {
            assert!(stop_turn_id.is_none());
            assert_eq!(patch.get("usageLimitRecovery"), Some(&Value::Null));
            assert_eq!(patch.get("usageLimitRecoverySource"), Some(&Value::Null));
            assert_eq!(
                patch.get("usageLimitRecoveryCancelledAt"),
                Some(&json!("2026-01-01T00:00:00.000Z"))
            );
            assert_eq!(
                patch.get("usageLimitRecoveryCancelledTurnId"),
                Some(&json!("turn-limit"))
            );
            assert!(patch.get("goalPausedAt").is_none());
        }
        UsageLimitInterruptPlan::Noop => panic!("expected cancel"),
    }
}

#[test]
fn usage_limit_interrupt_resuming_recovery_targets_resumed_turn() {
    let recovery = json!({
        "id":"r1","state":"resuming","turnId":"turn-limit","resumedTurnId":"turn-resumed"
    });
    match plan_usage_limit_interrupt(&recovery, "r1", None, None, "2026-01-01T00:00:00.000Z") {
        UsageLimitInterruptPlan::Cancel {
            patch,
            stop_turn_id,
        } => {
            assert_eq!(stop_turn_id.as_deref(), Some("turn-resumed"));
            assert_eq!(
                patch.get("usageLimitRecoveryCancelledTurnId"),
                Some(&json!("turn-resumed"))
            );
        }
        UsageLimitInterruptPlan::Noop => panic!("expected cancel"),
    }
}

#[test]
fn usage_limit_interrupt_resuming_without_resumed_turn_cancels_only() {
    let recovery = json!({"id":"r1","state":"resuming","turnId":"turn-limit"});
    match plan_usage_limit_interrupt(&recovery, "r1", None, None, "2026-01-01T00:00:00.000Z") {
        UsageLimitInterruptPlan::Cancel {
            patch,
            stop_turn_id,
        } => {
            assert!(stop_turn_id.is_none());
            assert_eq!(
                patch.get("usageLimitRecoveryCancelledTurnId"),
                Some(&json!("turn-limit"))
            );
        }
        UsageLimitInterruptPlan::Noop => panic!("expected cancel"),
    }
}

#[test]
fn usage_limit_interrupt_pauses_only_unpaused_active_goal() {
    let recovery = json!({"id":"r1","state":"waiting","turnId":"turn-limit"});
    let cancel = |goal: Option<&str>, paused: Option<&str>| match plan_usage_limit_interrupt(
        &recovery,
        "r1",
        goal,
        paused,
        "2026-01-01T00:00:00.000Z",
    ) {
        UsageLimitInterruptPlan::Cancel { patch, .. } => patch,
        UsageLimitInterruptPlan::Noop => panic!("expected cancel"),
    };
    assert_eq!(
        cancel(Some("Ship it"), None).get("goalPausedAt"),
        Some(&json!("2026-01-01T00:00:00.000Z"))
    );
    assert!(
        cancel(Some("Ship it"), Some("2026-01-01T00:00:00.000Z"))
            .get("goalPausedAt")
            .is_none()
    );
    assert!(cancel(Some("  "), None).get("goalPausedAt").is_none());
    assert!(cancel(None, None).get("goalPausedAt").is_none());
}

#[test]
fn usage_limit_interrupt_event_overrides_turn_and_omits_recovery_marker() {
    let mut command = Map::new();
    command.insert("commandId".into(), json!("stop-owned-continuation"));
    command.insert("usageLimitRecoveryId".into(), json!("r1"));
    command.insert("turnId".into(), json!("stale-turn"));
    command.insert("requestedBy".into(), json!("user"));
    let event = usage_limit_interrupt_requested_event(
        &command,
        "t",
        "2026-01-01T00:00:00.000Z",
        "turn-resumed",
    );
    assert_eq!(event.event_type, "thread.turn-interrupt-requested");
    assert_eq!(
        event.payload,
        json!({
            "threadId": "t",
            "turnId": "turn-resumed",
            "requestedBy": "user",
            "createdAt": "2026-01-01T00:00:00.000Z",
        })
    );
    assert!(event.payload.get("usageLimitRecoveryId").is_none());
}
