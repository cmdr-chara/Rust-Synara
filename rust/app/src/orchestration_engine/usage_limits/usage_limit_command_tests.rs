use super::*;

fn test_conn() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE projection_threads (
           thread_id TEXT PRIMARY KEY,
           project_id TEXT NOT NULL DEFAULT 'p',
           title TEXT,
           updated_at TEXT NOT NULL,
           runtime_mode TEXT NOT NULL DEFAULT 'full-access',
           interaction_mode TEXT NOT NULL DEFAULT 'default',
           model_selection_json TEXT,
           latest_turn_id TEXT,
           deleted_at TEXT,
           archived_at TEXT,
           settled_at TEXT,
           parent_thread_id TEXT,
           snoozed_until TEXT,
           snooze_reminder_at TEXT,
           latest_user_message_at TEXT,
           latest_human_message_at TEXT,
           sidechat_expired_at TEXT,
           claude_cache_review_json TEXT,
           pending_approval_count INTEGER NOT NULL DEFAULT 0,
           pending_user_input_count INTEGER NOT NULL DEFAULT 0,
           usage_limit_recovery_json TEXT,
           usage_limit_recovery_source_json TEXT,
           usage_limit_recovery_cancelled_at TEXT,
           usage_limit_recovery_cancelled_turn_id TEXT,
           usage_limit_recovery_last_reset_at TEXT,
           goal TEXT,
           goal_started_at TEXT,
           goal_paused_at TEXT,
           goal_achievements_json TEXT
         );
         CREATE TABLE projection_thread_sessions (
           thread_id TEXT PRIMARY KEY,
           status TEXT NOT NULL,
           active_turn_id TEXT
         );
         CREATE TABLE projection_turns (
           row_id INTEGER PRIMARY KEY AUTOINCREMENT,
           thread_id TEXT NOT NULL,
           turn_id TEXT,
           state TEXT,
           requested_at TEXT
         );
         CREATE TABLE orchestration_events (
           sequence INTEGER PRIMARY KEY AUTOINCREMENT,
           event_id TEXT NOT NULL UNIQUE,
           aggregate_kind TEXT NOT NULL,
           stream_id TEXT NOT NULL,
           stream_version INTEGER NOT NULL,
           event_type TEXT NOT NULL,
           occurred_at TEXT NOT NULL,
           command_id TEXT,
           causation_event_id TEXT,
           correlation_id TEXT,
           actor_kind TEXT NOT NULL,
           payload_json TEXT NOT NULL,
           metadata_json TEXT NOT NULL
         );
         CREATE TABLE orchestration_command_receipts (
           command_id TEXT PRIMARY KEY,
           aggregate_kind TEXT NOT NULL,
           aggregate_id TEXT NOT NULL,
           accepted_at TEXT NOT NULL,
           result_sequence INTEGER NOT NULL,
           status TEXT NOT NULL,
           error TEXT,
           fingerprint_version INTEGER,
           command_fingerprint TEXT
         );
         CREATE TABLE projection_state (
           projector TEXT PRIMARY KEY,
           last_applied_sequence INTEGER NOT NULL,
           updated_at TEXT NOT NULL
         );",
    )
    .unwrap();
    conn
}

fn seed_thread(
    conn: &Connection,
    updated_at: &str,
    recovery: Option<&Value>,
    source: Option<&Value>,
    goal: Option<&str>,
    goal_paused_at: Option<&str>,
) {
    conn.execute(
        "INSERT INTO projection_threads (thread_id, updated_at, model_selection_json, \
           usage_limit_recovery_json, usage_limit_recovery_source_json, goal, \
           goal_started_at, goal_paused_at) \
         VALUES ('t', ?1, '{\"provider\":\"codex\",\"model\":\"gpt-5-codex\"}', ?2, ?3, ?4, \
           '2026-01-01T00:00:00.000Z', ?5)",
        params![
            updated_at,
            recovery.map(Value::to_string),
            source.map(Value::to_string),
            goal,
            goal_paused_at,
        ],
    )
    .unwrap();
}

fn set_recovery(conn: &Connection, recovery: Option<&Value>) {
    conn.execute(
        "UPDATE projection_threads SET usage_limit_recovery_json = ?1 WHERE thread_id = 't'",
        params![recovery.map(Value::to_string)],
    )
    .unwrap();
}

fn recovery(conn: &Connection) -> Value {
    let raw: Option<String> = conn
        .query_row(
            "SELECT usage_limit_recovery_json FROM projection_threads WHERE thread_id = 't'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    raw.map(|raw| serde_json::from_str(&raw).unwrap())
        .unwrap_or(Value::Null)
}

fn source(conn: &Connection) -> Value {
    let raw: Option<String> = conn
        .query_row(
            "SELECT usage_limit_recovery_source_json FROM projection_threads \
             WHERE thread_id = 't'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    raw.map(|raw| serde_json::from_str(&raw).unwrap())
        .unwrap_or(Value::Null)
}

fn thread_updated_at(conn: &Connection) -> String {
    conn.query_row(
        "SELECT updated_at FROM projection_threads WHERE thread_id = 't'",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

fn set_session_active_turn(conn: &Connection, active_turn: Option<&str>) {
    conn.execute(
        "INSERT OR REPLACE INTO projection_thread_sessions (thread_id, status, active_turn_id) \
         VALUES ('t', 'running', ?1)",
        params![active_turn],
    )
    .unwrap();
}

fn insert_turn(conn: &Connection, turn_id: Option<&str>, state: &str, requested_at: &str) {
    conn.execute(
        "INSERT INTO projection_turns (thread_id, turn_id, state, requested_at) \
         VALUES ('t', ?1, ?2, ?3)",
        params![turn_id, state, requested_at],
    )
    .unwrap();
}

fn base_command(command_type: &str) -> Map<String, Value> {
    let mut command = Map::new();
    command.insert("type".into(), json!(command_type));
    command.insert("commandId".into(), json!(format!("cmd-{}", uuid_v4())));
    command.insert("threadId".into(), json!("t"));
    command.insert("createdAt".into(), json!("2026-01-01T00:00:00.000Z"));
    command
}

fn dispatch(conn: &Connection, command: &Map<String, Value>) -> Result<Value, WsErr> {
    usage_limit_dispatch_with_conn(conn, command)
}

fn latest_event(conn: &Connection) -> (String, Value) {
    conn.query_row(
        "SELECT event_type, payload_json FROM orchestration_events \
         ORDER BY sequence DESC LIMIT 1",
        [],
        |row| {
            let event_type: String = row.get(0)?;
            let payload: String = row.get(1)?;
            Ok((event_type, serde_json::from_str(&payload).unwrap()))
        },
    )
    .unwrap()
}

fn event_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM orchestration_events", [], |row| {
        row.get(0)
    })
    .unwrap()
}

fn no_op_payload(payload: &Value) -> bool {
    payload.as_object().is_some_and(|object| object.len() == 2)
        && payload.get("threadId") == Some(&json!("t"))
        && payload
            .get("updatedAt")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
}

#[test]
fn admit_replaces_pending_source_monotonically_and_guards_resuming_episode() {
    let conn = test_conn();
    let recovery_value = json!({
        "id": "r1",
        "state": "resuming",
        "turnId": "turn-limit",
        "policyEpoch": 0
    });
    let existing_source = json!({
        "turnId": "pending:2",
        "bindingKey": "admission",
        "admissionSequence": 2,
        "policyEpoch": 0
    });
    seed_thread(
        &conn,
        "2026-01-01T00:00:00.000Z",
        Some(&recovery_value),
        Some(&existing_source),
        None,
        None,
    );

    let admit = |sequence: i64, recovery_id: Option<&str>, epoch: i64| {
        let mut command = base_command("thread.usage-limit.admit");
        command.insert("admissionSequence".into(), json!(sequence));
        command.insert("policyEpoch".into(), json!(epoch));
        if let Some(recovery_id) = recovery_id {
            command.insert("recoveryId".into(), json!(recovery_id));
        }
        command
    };

    dispatch(&conn, &admit(1, Some("r1"), 0)).unwrap();
    let (event_type, payload) = latest_event(&conn);
    assert_eq!(event_type, "thread.meta-updated");
    assert!(no_op_payload(&payload));
    assert_eq!(source(&conn), existing_source);
    assert_eq!(
        thread_updated_at(&conn),
        payload.get("updatedAt").and_then(Value::as_str).unwrap()
    );

    dispatch(&conn, &admit(2, Some("r1"), 0)).unwrap();
    let (_, payload) = latest_event(&conn);
    assert_eq!(
        payload.get("usageLimitRecoverySource"),
        Some(&existing_source)
    );

    dispatch(&conn, &admit(3, Some("r1"), 0)).unwrap();
    let (_, payload) = latest_event(&conn);
    assert_eq!(
        payload.get("usageLimitRecoverySource"),
        Some(&json!({
            "turnId": "pending:3",
            "bindingKey": "admission",
            "admissionSequence": 3,
            "policyEpoch": 0
        }))
    );
    assert_eq!(
        source(&conn),
        json!({
            "turnId": "pending:3",
            "bindingKey": "admission",
            "admissionSequence": 3,
            "policyEpoch": 0
        })
    );

    for command in [
        admit(9, Some("stale-episode"), 0),
        admit(9, Some("r1"), 1),
    ] {
        dispatch(&conn, &command).unwrap();
        let (_, payload) = latest_event(&conn);
        assert!(no_op_payload(&payload));
        assert_eq!(
            source(&conn).get("admissionSequence"),
            Some(&json!(3))
        );
    }
    set_recovery(
        &conn,
        Some(&json!({
            "id": "r1",
            "state": "waiting",
            "turnId": "turn-limit",
            "policyEpoch": 0
        })),
    );
    dispatch(&conn, &admit(9, Some("r1"), 0)).unwrap();
    assert_eq!(source(&conn).get("admissionSequence"), Some(&json!(3)));
    // Without a recoveryId guard, an admission still replaces the source.
    dispatch(&conn, &admit(4, None, 0)).unwrap();
    assert_eq!(
        source(&conn),
        json!({
            "turnId": "pending:4",
            "bindingKey": "admission",
            "admissionSequence": 4,
            "policyEpoch": 0
        })
    );
}

#[test]
fn source_binds_only_the_live_turn_and_expected_binding() {
    let conn = test_conn();
    let existing_source = json!({
        "turnId": "pending:2",
        "bindingKey": "admission",
        "admissionSequence": 2,
        "policyEpoch": 0
    });
    seed_thread(
        &conn,
        "2026-01-01T00:00:00.000Z",
        None,
        Some(&existing_source),
        None,
        None,
    );
    set_session_active_turn(&conn, Some("turn-live"));

    let source_command = |turn_id: &str, binding_key: &str, expected: Option<&str>, seq: Option<i64>| {
        let mut command = base_command("thread.usage-limit.source");
        let mut source = Map::new();
        source.insert("turnId".into(), json!(turn_id));
        source.insert("bindingKey".into(), json!(binding_key));
        source.insert("policyEpoch".into(), json!(0));
        if let Some(seq) = seq {
            source.insert("admissionSequence".into(), json!(seq));
        }
        command.insert("source".into(), Value::Object(source));
        if let Some(expected) = expected {
            command.insert("expectedBindingKey".into(), json!(expected));
        }
        command
    };

    dispatch(
        &conn,
        &source_command("turn-live", "detected", Some("admission"), None),
    )
    .unwrap();
    let (_, payload) = latest_event(&conn);
    assert_eq!(
        payload.get("usageLimitRecoverySource"),
        Some(&json!({
            "turnId": "turn-live",
            "bindingKey": "detected",
            "policyEpoch": 0
        }))
    );
    assert_eq!(
        source(&conn),
        json!({
            "turnId": "turn-live",
            "bindingKey": "detected",
            "policyEpoch": 0
        })
    );

    dispatch(
        &conn,
        &source_command("turn-live", "other", Some("admission"), None),
    )
    .unwrap();
    let (_, payload) = latest_event(&conn);
    assert!(no_op_payload(&payload));
    assert_eq!(source(&conn).get("bindingKey"), Some(&json!("detected")));

    set_session_active_turn(&conn, Some("replacement-live-turn"));
    dispatch(
        &conn,
        &source_command("turn-live", "other", None, Some(7)),
    )
    .unwrap();
    let (_, payload) = latest_event(&conn);
    assert!(no_op_payload(&payload));
    assert_eq!(source(&conn).get("bindingKey"), Some(&json!("detected")));

    set_session_active_turn(&conn, Some("turn-live"));
    dispatch(
        &conn,
        &source_command("turn-live", "detected", None, Some(7)),
    )
    .unwrap();
    assert_eq!(source(&conn).get("admissionSequence"), Some(&json!(7)));

    conn.execute(
        "DELETE FROM projection_thread_sessions WHERE thread_id = 't'",
        [],
    )
    .unwrap();
    dispatch(
        &conn,
        &source_command("turn-live", "detected", None, None),
    )
    .unwrap();
    let (_, payload) = latest_event(&conn);
    assert!(no_op_payload(&payload));
}

#[test]
fn started_and_finish_transition_only_the_matching_resuming_turn() {
    let conn = test_conn();
    let recovery_value = json!({
        "id": "r1",
        "state": "resuming",
        "turnId": "turn-limit",
        "bindingKey": "detected",
        "policyEpoch": 0
    });
    seed_thread(
        &conn,
        "2026-01-01T00:00:00.000Z",
        Some(&recovery_value),
        None,
        None,
        None,
    );

    let started = |recovery_id: &str, turn_id: &str| {
        let mut command = base_command("thread.usage-limit.started");
        command.insert("recoveryId".into(), json!(recovery_id));
        command.insert("turnId".into(), json!(turn_id));
        command
    };
    let finish = |recovery_id: &str, turn_id: &str| {
        let mut command = base_command("thread.usage-limit.finish");
        command.insert("recoveryId".into(), json!(recovery_id));
        command.insert("turnId".into(), json!(turn_id));
        command
    };

    dispatch(&conn, &started("other-episode", "turn-resumed")).unwrap();
    let (_, payload) = latest_event(&conn);
    assert!(no_op_payload(&payload));
    assert_eq!(recovery(&conn), recovery_value);

    dispatch(&conn, &started("r1", "turn-resumed")).unwrap();
    assert_eq!(
        recovery(&conn).get("resumedTurnId"),
        Some(&json!("turn-resumed"))
    );
    assert_eq!(recovery(&conn).get("state"), Some(&json!("resuming")));

    dispatch(&conn, &started("r1", "different-turn")).unwrap();
    let (_, payload) = latest_event(&conn);
    assert!(no_op_payload(&payload));
    assert_eq!(
        recovery(&conn).get("resumedTurnId"),
        Some(&json!("turn-resumed"))
    );

    dispatch(&conn, &finish("r1", "different-turn")).unwrap();
    let (_, payload) = latest_event(&conn);
    assert!(no_op_payload(&payload));
    assert_eq!(
        recovery(&conn).get("resumedTurnId"),
        Some(&json!("turn-resumed"))
    );

    dispatch(&conn, &finish("r1", "turn-resumed")).unwrap();
    assert_eq!(recovery(&conn), Value::Null);
    let is_sql_null: bool = conn
        .query_row(
            "SELECT usage_limit_recovery_json IS NULL FROM projection_threads \
             WHERE thread_id = 't'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(is_sql_null);

    set_recovery(
        &conn,
        Some(&json!({
            "id": "r1",
            "state": "waiting",
            "turnId": "turn-limit",
            "policyEpoch": 0
        })),
    );
    dispatch(&conn, &finish("r1", "turn-limit")).unwrap();
    let (_, payload) = latest_event(&conn);
    assert!(no_op_payload(&payload));
    assert_eq!(recovery(&conn).get("state"), Some(&json!("waiting")));

    set_recovery(&conn, None);
    dispatch(&conn, &finish("r1", "turn-limit")).unwrap();
    let (_, payload) = latest_event(&conn);
    assert!(no_op_payload(&payload));
    assert_eq!(recovery(&conn), Value::Null);
}

#[test]
fn cancel_turn_matches_exact_bound_latest_or_active_turn_and_clears_owned_recovery() {
    let conn = test_conn();
    let recovery_value = json!({
        "id": "r1",
        "state": "resuming",
        "turnId": "turn-failed",
        "resumedTurnId": "turn-resumed",
        "bindingKey": "detected",
        "policyEpoch": 0,
        "goalPausedAt": "2026-01-01T00:00:00.000Z"
    });
    seed_thread(
        &conn,
        "2026-01-01T00:00:00.000Z",
        Some(&recovery_value),
        None,
        Some("Ship the release"),
        None,
    );
    set_session_active_turn(&conn, Some("turn-live"));
    insert_turn(&conn, None, "pending", "2026-01-03T00:00:00.000Z");
    insert_turn(&conn, Some("turn-failed"), "error", "2026-01-02T00:00:00.000Z");
    insert_turn(&conn, Some("turn-other"), "completed", "2026-01-01T00:00:00.000Z");

    let cancel_turn = |recovery_id: &str, source_turn_id: &str, turn_id: &str| {
        let mut command = base_command("thread.usage-limit.cancel-turn");
        command.insert("recoveryId".into(), json!(recovery_id));
        command.insert("sourceTurnId".into(), json!(source_turn_id));
        command.insert("turnId".into(), json!(turn_id));
        command
    };

    dispatch(&conn, &cancel_turn("r1", "turn-stale", "turn-stale-2")).unwrap();
    let (_, payload) = latest_event(&conn);
    assert!(no_op_payload(&payload));
    assert_eq!(recovery(&conn), recovery_value);
    assert_eq!(
        payload.get("usageLimitRecoveryCancelledTurnId"),
        None
    );

    dispatch(&conn, &cancel_turn("r1", "turn-failed", "turn-cancelled")).unwrap();
    let (_, payload) = latest_event(&conn);
    assert_eq!(
        payload.get("updatedAt"),
        payload.get("usageLimitRecoveryCancelledAt")
    );
    assert_eq!(
        payload.get("usageLimitRecoveryCancelledTurnId"),
        Some(&json!("turn-cancelled"))
    );
    assert_eq!(payload.get("goalPausedAt"), payload.get("updatedAt"));
    assert_eq!(recovery(&conn), Value::Null);
    assert_eq!(
        conn.query_row(
            "SELECT usage_limit_recovery_cancelled_at IS NOT NULL FROM projection_threads \
             WHERE thread_id = 't'",
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap(),
        true
    );

    let recovery_value = json!({
        "id": "r1",
        "state": "resuming",
        "turnId": "turn-failed",
        "resumedTurnId": "turn-resumed",
        "bindingKey": "detected",
        "policyEpoch": 0,
        "goalPausedAt": "2026-01-01T00:00:00.000Z"
    });
    set_recovery(&conn, Some(&recovery_value));
    dispatch(&conn, &cancel_turn("other-episode", "turn-failed", "turn-failed")).unwrap();
    assert_eq!(
        latest_event(&conn).1.get("usageLimitRecoveryCancelledTurnId"),
        Some(&json!("turn-failed"))
    );
    // The recovery's own turnId still matches the cancelled command turn.
    assert_eq!(recovery(&conn), Value::Null);

    set_recovery(
        &conn,
        Some(&json!({
            "id": "r2",
            "state": "resuming",
            "turnId": "turn-unrelated",
            "bindingKey": "detected",
            "policyEpoch": 0
        })),
    );
    dispatch(&conn, &cancel_turn("r2", "turn-failed", "turn-other-cancel")).unwrap();
    assert_eq!(
        latest_event(&conn).1.get("usageLimitRecoveryCancelledTurnId"),
        Some(&json!("turn-other-cancel"))
    );
    assert_eq!(recovery(&conn), Value::Null);

    set_recovery(
        &conn,
        Some(&json!({
            "id": "r3",
            "state": "resuming",
            "turnId": "turn-unrelated",
            "bindingKey": "detected",
            "policyEpoch": 0
        })),
    );
    dispatch(&conn, &cancel_turn("r3", "turn-other", "turn-live")).unwrap();
    let (_, payload) = latest_event(&conn);
    assert_eq!(
        payload.get("usageLimitRecoveryCancelledTurnId"),
        Some(&json!("turn-live"))
    );
    assert_eq!(recovery(&conn), Value::Null);

    set_recovery(
        &conn,
        Some(&json!({
            "id": "r4",
            "state": "resuming",
            "turnId": "turn-unrelated",
            "resumedTurnId": "turn-resumed-unrelated",
            "bindingKey": "detected",
            "policyEpoch": 0
        })),
    );
    dispatch(&conn, &cancel_turn("other-episode", "turn-failed", "turn-keep-recovery")).unwrap();
    let (_, payload) = latest_event(&conn);
    assert_eq!(
        payload.get("usageLimitRecoveryCancelledTurnId"),
        Some(&json!("turn-keep-recovery"))
    );
    assert_eq!(recovery(&conn).get("id"), Some(&json!("r4")));
    assert!(payload.get("goalPausedAt").is_none());
}

#[test]
fn latest_turn_ignores_pending_rows_and_breaks_ties_by_turn_id() {
    let conn = test_conn();
    insert_turn(&conn, None, "pending", "2026-01-05T00:00:00.000Z");
    insert_turn(&conn, Some("turn-a"), "completed", "2026-01-04T00:00:00.000Z");
    insert_turn(&conn, Some("turn-b"), "completed", "2026-01-04T00:00:00.000Z");
    assert_eq!(
        latest_turn(&conn, "t"),
        Some((
            "turn-b".to_string(),
            "completed".to_string(),
            "2026-01-04T00:00:00.000Z".to_string()
        ))
    );
}

#[test]
fn usage_limit_commands_validate_required_schema_fields() {
    let conn = test_conn();
    seed_thread(
        &conn,
        "2026-01-01T00:00:00.000Z",
        None,
        None,
        None,
        None,
    );

    let rejects = |command_type: &str, mutate: &dyn Fn(&mut Map<String, Value>)| {
        let mut command = base_command(command_type);
        mutate(&mut command);
        assert!(
            dispatch(&conn, &command).is_err(),
            "expected invalid command rejection for {command_type}"
        );
    };

    rejects("thread.usage-limit.admit", &|command| {
        command.remove("commandId");
    });
    rejects("thread.usage-limit.admit", &|command| {
        command.insert("threadId".into(), json!("  "));
    });
    rejects("thread.usage-limit.admit", &|command| {
        command.remove("createdAt");
    });
    rejects("thread.usage-limit.admit", &|command| {
        command.insert("policyEpoch".into(), json!(0));
    });
    rejects("thread.usage-limit.admit", &|command| {
        command.insert("admissionSequence".into(), json!(-1));
        command.insert("policyEpoch".into(), json!(0));
    });
    rejects("thread.usage-limit.admit", &|command| {
        command.insert("admissionSequence".into(), json!(1));
        command.insert("policyEpoch".into(), json!("0"));
    });
    rejects("thread.usage-limit.admit", &|command| {
        command.insert("admissionSequence".into(), json!(1));
        command.insert("policyEpoch".into(), json!(0));
        command.insert("recoveryId".into(), json!(" "));
    });
    rejects("thread.usage-limit.source", &|command| {
        command.remove("source");
    });
    rejects("thread.usage-limit.source", &|command| {
        command.insert("source".into(), json!([]));
    });
    rejects("thread.usage-limit.source", &|command| {
        command.insert("source".into(), json!({"turnId": "", "bindingKey": "k", "policyEpoch": 0}));
    });
    rejects("thread.usage-limit.source", &|command| {
        command.insert("source".into(), json!({"turnId": "turn", "bindingKey": " ", "policyEpoch": 0}));
    });
    rejects("thread.usage-limit.source", &|command| {
        command.insert("source".into(), json!({"turnId": "turn", "bindingKey": "k", "policyEpoch": -1}));
    });
    rejects("thread.usage-limit.source", &|command| {
        command.insert("source".into(), json!({"turnId": "turn", "bindingKey": "k", "policyEpoch": 0, "admissionSequence": -1}));
    });
    rejects("thread.usage-limit.source", &|command| {
        command.insert("source".into(), json!({"turnId": "turn", "bindingKey": "k", "policyEpoch": 0}));
        command.insert("expectedBindingKey".into(), Value::Null);
    });
    rejects("thread.usage-limit.started", &|command| {
        command.insert("recoveryId".into(), json!("r1"));
    });
    rejects("thread.usage-limit.finish", &|command| {
        command.insert("recoveryId".into(), json!(" "));
        command.insert("turnId".into(), json!("turn"));
    });
    rejects("thread.usage-limit.finish", &|command| {
        command.insert("recoveryId".into(), json!("r1"));
        command.insert("turnId".into(), json!(null));
    });
    rejects("thread.usage-limit.cancel-turn", &|command| {
        command.insert("recoveryId".into(), json!("r1"));
        command.insert("sourceTurnId".into(), json!("turn"));
    });
    rejects("thread.usage-limit.cancel-turn", &|command| {
        command.insert("recoveryId".into(), json!("r1"));
        command.insert("sourceTurnId".into(), json!(" "));
        command.insert("turnId".into(), json!("turn"));
    });
    assert_eq!(event_count(&conn), 0);
    let receipts: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM orchestration_command_receipts",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(receipts, 0);
}

#[test]
fn stale_metadata_receipt_is_committed_and_projects_updated_at() {
    let conn = test_conn();
    let recovery_value = json!({
        "id": "r1",
        "state": "waiting",
        "turnId": "turn-limit",
        "policyEpoch": 0
    });
    seed_thread(
        &conn,
        "2026-01-01T00:00:00.000Z",
        Some(&recovery_value),
        None,
        None,
        None,
    );
    let mut command = base_command("thread.usage-limit.admit");
    command.insert("recoveryId".into(), json!("other-episode"));
    command.insert("admissionSequence".into(), json!(1));
    command.insert("policyEpoch".into(), json!(0));
    let command_id = command.get("commandId").and_then(Value::as_str).unwrap().to_string();
    let result = dispatch(&conn, &command).unwrap();
    let sequence = result.get("sequence").and_then(Value::as_i64).unwrap();
    let (event_type, payload) = latest_event(&conn);
    assert_eq!(event_type, "thread.meta-updated");
    assert!(no_op_payload(&payload));
    assert_eq!(
        thread_updated_at(&conn),
        payload.get("updatedAt").and_then(Value::as_str).unwrap()
    );
    assert_eq!(recovery(&conn), recovery_value);
    let (status, result_sequence): (String, i64) = conn
        .query_row(
            "SELECT status, result_sequence FROM orchestration_command_receipts \
             WHERE command_id = ?1",
            params![command_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "accepted");
    assert_eq!(result_sequence, sequence);
}

#[test]
fn schedule_and_resume_enforce_numeric_epochs_with_legacy_row_compatibility() {
    let conn = test_conn();
    let source_value = json!({
        "turnId": "turn-limit",
        "bindingKey": "detection",
        "policyEpoch": 1
    });
    seed_thread(
        &conn,
        "2026-01-01T00:00:00.000Z",
        None,
        Some(&source_value),
        None,
        None,
    );
    insert_turn(&conn, Some("turn-limit"), "error", "2026-01-01T00:00:00.000Z");

    let schedule = |epoch: Value, source_epoch: Value| {
        conn.execute(
            "UPDATE projection_threads SET usage_limit_recovery_source_json = ?1 \
             WHERE thread_id = 't'",
            params![json!({
                "turnId": "turn-limit",
                "bindingKey": "detection",
                "policyEpoch": source_epoch,
            })
            .to_string()],
        )
        .unwrap();
        let mut command = base_command("thread.usage-limit.schedule");
        command.insert("createdAt".into(), json!("2026-01-01T00:00:00.000Z"));
        command.insert(
            "recovery".into(),
            json!({
                "id": "r1",
                "turnId": "turn-limit",
                "bindingKey": "detection",
                "policyEpoch": epoch,
                "resetAt": "2026-06-01T00:00:00.000Z",
                "provider": "codex",
                "providerInstanceId": "codex",
                "model": "gpt-5-codex",
            }),
        );
        command
    };

    dispatch(&conn, &schedule(json!(0), json!(1))).unwrap();
    let (_, payload) = latest_event(&conn);
    assert!(no_op_payload(&payload));
    assert_eq!(recovery(&conn), Value::Null);

    dispatch(&conn, &schedule(json!(0), json!(0))).unwrap();
    assert_eq!(recovery(&conn).get("state"), Some(&json!("waiting")));

    set_recovery(&conn, None);
    dispatch(&conn, &schedule(json!("codex-turn-1"), json!("codex-turn-1"))).unwrap();
    assert_eq!(recovery(&conn).get("state"), Some(&json!("waiting")));

    set_recovery(&conn, None);
    let resume_recovery = |policy_epoch: Value| {
        set_recovery(
            &conn,
            Some(&json!({
                "id": "r1",
                "state": "waiting",
                "turnId": "turn-limit",
                "bindingKey": "detection",
                "policyEpoch": policy_epoch,
                "resetAt": "2020-01-01T00:00:00.000Z",
                "provider": "codex",
                "providerInstanceId": "codex",
                "model": "gpt-5-codex",
            })),
        );
        let mut command = base_command("thread.usage-limit.resume");
        command.insert("recoveryId".into(), json!("r1"));
        command.insert("policyEpoch".into(), json!(0));
        command
    };

    dispatch(&conn, &resume_recovery(json!(1))).unwrap();
    assert_eq!(recovery(&conn), Value::Null);

    dispatch(&conn, &resume_recovery(json!(0))).unwrap();
    assert_eq!(recovery(&conn).get("state"), Some(&json!("resuming")));
    let (_, continuation) = latest_event(&conn);
    assert_eq!(
        continuation["usageLimitRecovery"]["policyEpoch"],
        json!(0)
    );

    set_recovery(&conn, None);
    dispatch(&conn, &resume_recovery(json!("codex-turn-1"))).unwrap();
    assert_eq!(recovery(&conn).get("state"), Some(&json!("resuming")));

    set_recovery(
        &conn,
        Some(&json!({
            "id": "r1",
            "state": "resuming",
            "turnId": "turn-limit",
            "bindingKey": "detection",
            "policyEpoch": "codex-turn-1"
        })),
    );
    let mut admit = base_command("thread.usage-limit.admit");
    admit.insert("recoveryId".into(), json!("r1"));
    admit.insert("admissionSequence".into(), json!(9));
    admit.insert("policyEpoch".into(), json!(0));
    dispatch(&conn, &admit).unwrap();
    assert_eq!(source(&conn).get("admissionSequence"), Some(&json!(9)));
    assert_eq!(source(&conn).get("policyEpoch"), Some(&json!(0)));
}

#[test]
fn recovery_scheduler_cancels_disabled_and_stale_epoch_waits() {
    let now_ms = iso_ms("2026-01-02T00:00:00.000Z").unwrap();
    let due = json!({
        "id": "due",
        "state": "waiting",
        "turnId": "turn-1",
        "bindingKey": "detection",
        "policyEpoch": 0,
        "resetAt": "2026-01-01T00:00:00.000Z"
    })
    .to_string();
    let future = json!({
        "id": "future",
        "state": "waiting",
        "turnId": "turn-2",
        "bindingKey": "detection",
        "policyEpoch": 0,
        "resetAt": "2026-01-03T00:00:00.000Z"
    })
    .to_string();
    let stale = json!({
        "id": "stale",
        "state": "waiting",
        "turnId": "turn-3",
        "bindingKey": "detection",
        "policyEpoch": 1,
        "resetAt": "2026-01-01T00:00:00.000Z"
    })
    .to_string();
    let legacy = json!({
        "id": "legacy",
        "state": "waiting",
        "turnId": "turn-4",
        "bindingKey": "detection",
        "policyEpoch": "codex-turn-4",
        "resetAt": "2026-01-01T00:00:00.000Z"
    })
    .to_string();
    let resuming = json!({
        "id": "resuming",
        "state": "resuming",
        "turnId": "turn-5",
        "bindingKey": "detection",
        "policyEpoch": 0,
        "resetAt": "2026-01-01T00:00:00.000Z"
    })
    .to_string();
    let rows = vec![
        ("t-due".to_string(), due),
        ("t-future".to_string(), future),
        ("t-stale".to_string(), stale),
        ("t-legacy".to_string(), legacy),
        ("t-resuming".to_string(), resuming),
        ("t-invalid".to_string(), "{broken".to_string()),
    ];

    let actions = plan_usage_limit_recovery_pass(&rows, true, 0, now_ms);
    assert_eq!(
        actions,
        vec![
            UsageRecoveryAction::Resume {
                thread_id: "t-due".into(),
                recovery_id: "due".into(),
                epoch: 0,
            },
            UsageRecoveryAction::Cancel {
                thread_id: "t-stale".into(),
                recovery_id: Some("stale".into()),
            },
            UsageRecoveryAction::Resume {
                thread_id: "t-legacy".into(),
                recovery_id: "legacy".into(),
                epoch: 0,
            },
        ]
    );

    let disabled = plan_usage_limit_recovery_pass(&rows, false, 0, now_ms);
    assert_eq!(
        disabled,
        vec![
            UsageRecoveryAction::Cancel {
                thread_id: "t-due".into(),
                recovery_id: Some("due".into()),
            },
            UsageRecoveryAction::Cancel {
                thread_id: "t-future".into(),
                recovery_id: Some("future".into()),
            },
            UsageRecoveryAction::Cancel {
                thread_id: "t-stale".into(),
                recovery_id: Some("stale".into()),
            },
            UsageRecoveryAction::Cancel {
                thread_id: "t-legacy".into(),
                recovery_id: Some("legacy".into()),
            },
            UsageRecoveryAction::Cancel {
                thread_id: "t-resuming".into(),
                recovery_id: Some("resuming".into()),
            },
        ]
    );

    let rolled = plan_usage_limit_recovery_pass(&rows, true, 1, now_ms);
    assert_eq!(
        rolled,
        vec![
            UsageRecoveryAction::Cancel {
                thread_id: "t-due".into(),
                recovery_id: Some("due".into()),
            },
            UsageRecoveryAction::Cancel {
                thread_id: "t-future".into(),
                recovery_id: Some("future".into()),
            },
            UsageRecoveryAction::Resume {
                thread_id: "t-stale".into(),
                recovery_id: "stale".into(),
                epoch: 1,
            },
            UsageRecoveryAction::Cancel {
                thread_id: "t-legacy".into(),
                recovery_id: Some("legacy".into()),
            },
            UsageRecoveryAction::Cancel {
                thread_id: "t-resuming".into(),
                recovery_id: Some("resuming".into()),
            },
        ]
    );
}

#[test]
fn detection_source_binding_requires_admitted_epoch_and_live_turn() {
    let conn = test_conn();
    seed_thread(
        &conn,
        "2026-01-01T00:00:00.000Z",
        None,
        Some(&json!({
            "turnId": "pending:7",
            "bindingKey": "admission",
            "admissionSequence": 7,
            "policyEpoch": 0
        })),
        None,
        None,
    );
    assert_eq!(
        usage_limit_detection_source_binding(&conn, "t", "turn-1", 0).as_deref(),
        Some("admission")
    );
    assert_eq!(
        usage_limit_detection_source_binding(&conn, "t", "turn-1", 1),
        None
    );
    assert_eq!(
        usage_limit_detection_source_binding(&conn, "t", "turn-1", 0),
        Some("admission".to_string())
    );

    conn.execute(
        "UPDATE projection_threads SET usage_limit_recovery_source_json = ?1 \
         WHERE thread_id = 't'",
        params![json!({
            "turnId": "turn-1",
            "bindingKey": "pending",
            "admissionSequence": 7,
            "policyEpoch": 0
        })
        .to_string()],
    )
    .unwrap();
    assert_eq!(
        usage_limit_detection_source_binding(&conn, "t", "turn-1", 0),
        None
    );

    conn.execute(
        "UPDATE projection_threads SET usage_limit_recovery_source_json = ?1, \
                usage_limit_recovery_cancelled_turn_id = 'turn-1' \
         WHERE thread_id = 't'",
        params![json!({
            "turnId": "turn-1",
            "bindingKey": "detection",
            "admissionSequence": 7,
            "policyEpoch": 0
        })
        .to_string()],
    )
    .unwrap();
    assert_eq!(
        usage_limit_detection_source_binding(&conn, "t", "turn-1", 0),
        None
    );
}
