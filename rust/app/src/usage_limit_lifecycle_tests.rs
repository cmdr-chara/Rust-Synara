    use super::*;

    fn lifecycle_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_projects (
               project_id TEXT PRIMARY KEY,
               workspace_root TEXT
             );
             CREATE TABLE projection_threads (
               thread_id TEXT PRIMARY KEY,
               project_id TEXT NOT NULL DEFAULT 'p',
               title TEXT,
               updated_at TEXT NOT NULL DEFAULT '',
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
               goal_paused_at TEXT
             );
             CREATE TABLE projection_thread_sessions (
               thread_id TEXT PRIMARY KEY,
               status TEXT NOT NULL,
               provider_name TEXT,
               provider_session_id TEXT,
               provider_thread_id TEXT,
               active_turn_id TEXT,
               last_error TEXT,
               updated_at TEXT,
               runtime_mode TEXT,
               provider_instance_id TEXT,
               last_activity_at TEXT
             );
             CREATE TABLE projection_turns (
               thread_id TEXT NOT NULL,
               turn_id TEXT,
               state TEXT,
               requested_at TEXT,
               started_at TEXT,
               completed_at TEXT,
               assistant_message_id TEXT,
               pending_message_id TEXT
             );
             CREATE TABLE projection_thread_messages (
               thread_id TEXT,
               turn_id TEXT,
               is_streaming INTEGER NOT NULL DEFAULT 0,
               updated_at TEXT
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
        recovery: Option<&Value>,
        source: Option<&Value>,
        cancelled_turn_id: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO projection_projects (project_id, workspace_root) \
             VALUES ('p', '/tmp/lifecycle-workspace')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_threads \
             (thread_id, project_id, title, updated_at, model_selection_json, \
              usage_limit_recovery_json, usage_limit_recovery_source_json, \
              usage_limit_recovery_cancelled_turn_id) \
             VALUES ('t', 'p', 'T', '2026-01-01T00:00:00.000Z', ?1, ?2, ?3, ?4)",
            params![
                json!({"provider":"codex","instanceId":"codex","model":"gpt-5-codex"})
                    .to_string(),
                recovery.map(Value::to_string),
                source.map(Value::to_string),
                cancelled_turn_id,
            ],
        )
        .unwrap();
    }

    fn seed_session(
        conn: &Connection,
        status: &str,
        active_turn_id: Option<&str>,
        provider: &str,
    ) {
        conn.execute(
            "INSERT OR REPLACE INTO projection_thread_sessions \
             (thread_id, status, provider_name, active_turn_id, runtime_mode, updated_at) \
             VALUES ('t', ?1, ?2, ?3, 'full-access', '2026-01-01T00:00:00.000Z')",
            params![status, provider, active_turn_id],
        )
        .unwrap();
    }

    fn seed_turn(conn: &Connection, turn_id: &str, state: &str) {
        conn.execute(
            "INSERT INTO projection_turns (thread_id, turn_id, state, requested_at) \
             VALUES ('t', ?1, ?2, '2026-01-01T00:00:00.000Z')",
            params![turn_id, state],
        )
        .unwrap();
    }

    fn seed_event(
        conn: &Connection,
        sequence: i64,
        event_type: &str,
        payload: &Value,
    ) {
        conn.execute(
            "INSERT INTO orchestration_events \
             (sequence, event_id, aggregate_kind, stream_id, stream_version, event_type, \
              occurred_at, command_id, causation_event_id, correlation_id, actor_kind, \
              payload_json, metadata_json) \
             VALUES (?1, ?2, 'thread', 't', 1, ?3, '2026-01-01T00:00:00.000Z', 'seed', \
                     NULL, NULL, 'client', ?4, '{}')",
            params![sequence, uuid_v4(), event_type, payload.to_string()],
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

    fn event_count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM orchestration_events", [], |row| {
            row.get(0)
        })
        .unwrap()
    }

    fn event_payloads(conn: &Connection, event_type: &str) -> Vec<Value> {
        let mut statement = conn
            .prepare(
                "SELECT payload_json FROM orchestration_events \
                 WHERE event_type = ?1 ORDER BY sequence ASC",
            )
            .unwrap();
        statement
            .query_map(params![event_type], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|row| serde_json::from_str(&row.unwrap()).unwrap())
            .collect()
    }

    #[test]
    fn turn_start_freezes_admitted_source_and_resolves_detection_binding() {
        let conn = lifecycle_conn();
        let pending_source = json!({
            "turnId": "pending:7",
            "bindingKey": "admission",
            "admissionSequence": 7,
            "policyEpoch": 0
        });
        seed_thread(&conn, None, Some(&pending_source), None);
        seed_session(&conn, "running", Some("turn-1"), "codex");
        seed_turn(&conn, "turn-1", "error");

        let binding_override =
            |_: &str, _: &str, _: Option<&str>, _: Option<&str>| {
                Some("0123456789abcdefgh".to_string())
            };
        assert!(matches!(
            usage_limit_provider_turn_started_inner_with_binding(
                &conn,
                "t",
                "turn-1",
                true,
                0,
                binding_override,
            ),
            UsageLimitTurnStart::Continue
        ));
        let frozen = source(&conn);
        assert_eq!(frozen.get("turnId"), Some(&json!("turn-1")));
        assert_eq!(frozen.get("admissionSequence"), Some(&json!(7)));
        assert_eq!(frozen.get("policyEpoch"), Some(&json!(0)));
        let binding = frozen
            .get("bindingKey")
            .and_then(Value::as_str)
            .expect("resolved binding key");
        assert_ne!(binding, "admission");
        assert_ne!(binding, "pending");
        assert_eq!(binding.len(), 18);

        let meta = event_payloads(&conn, "thread.meta-updated");
        assert_eq!(meta.len(), 2);
        assert_eq!(
            meta[0]["usageLimitRecoverySource"]["bindingKey"],
            json!("pending")
        );
        assert_eq!(
            meta[1]["usageLimitRecoverySource"]["bindingKey"],
            json!(binding)
        );

        assert!(!dispatch_usage_limit_detection_with_policy(
            &conn,
            "t",
            "turn-1",
            "2099-01-01T00:00:00.000Z",
            "codex",
            false,
            0,
        ));
        assert!(dispatch_usage_limit_detection_with_policy(
            &conn,
            "t",
            "turn-1",
            "2099-01-01T00:00:00.000Z",
            "codex",
            true,
            0,
        ));
        assert_eq!(recovery(&conn)["state"], json!("waiting"));
        assert_eq!(recovery(&conn)["bindingKey"], json!(binding));
        assert_eq!(source(&conn)["bindingKey"], json!(binding));
        assert_eq!(
            usage_limit_detection_source_binding(&conn, "t", "turn-1", 0).as_deref(),
            Some(binding)
        );

        let before = event_count(&conn);
        assert!(dispatch_usage_limit_detection_with_policy(
            &conn,
            "t",
            "turn-1",
            "2099-01-01T00:00:00.000Z",
            "codex",
            true,
            0,
        ));
        assert_eq!(event_count(&conn), before);
    }

    #[test]
    fn turn_start_started_binds_resumed_turn_once() {
        let conn = lifecycle_conn();
        let recovery_value = json!({
            "id": "r1",
            "state": "resuming",
            "turnId": "turn-limit",
            "bindingKey": "binding",
            "policyEpoch": 0,
            "resetAt": "2026-01-02T00:00:00.000Z"
        });
        seed_thread(&conn, Some(&recovery_value), None, None);
        seed_session(&conn, "running", Some("turn-resumed"), "codex");
        seed_turn(&conn, "turn-resumed", "running");

        assert!(matches!(
            usage_limit_provider_turn_started_inner(&conn, "t", "turn-resumed", true, 0),
            UsageLimitTurnStart::Continue
        ));
        assert_eq!(
            recovery(&conn).get("resumedTurnId"),
            Some(&json!("turn-resumed"))
        );
        assert_eq!(recovery(&conn)["state"], json!("resuming"));
        let after_first = event_count(&conn);
        assert_eq!(after_first, 1);

        assert!(matches!(
            usage_limit_provider_turn_started_inner(&conn, "t", "turn-resumed", true, 0),
            UsageLimitTurnStart::Continue
        ));
        assert_eq!(event_count(&conn), after_first);

        conn.execute(
            "UPDATE projection_threads SET usage_limit_recovery_json = ?1 \
             WHERE thread_id = 't'",
            params![json!({
                "id": "r2",
                "state": "waiting",
                "turnId": "turn-limit",
                "bindingKey": "binding",
                "policyEpoch": 0
            })
            .to_string()],
        )
        .unwrap();
        let before_waiting = event_count(&conn);
        assert!(matches!(
            usage_limit_provider_turn_started_inner(&conn, "t", "turn-other", true, 0),
            UsageLimitTurnStart::Continue
        ));
        assert_eq!(event_count(&conn), before_waiting);
        assert!(recovery(&conn).get("resumedTurnId").is_none());
    }

    #[test]
    fn turn_end_finish_clears_matching_recovery_exactly_once() {
        let conn = lifecycle_conn();
        seed_thread(
            &conn,
            Some(&json!({
                "id": "r1",
                "state": "resuming",
                "turnId": "turn-limit",
                "resumedTurnId": "turn-resumed",
                "bindingKey": "binding",
                "policyEpoch": 0
            })),
            Some(&json!({
                "turnId": "turn-resumed",
                "bindingKey": "binding",
                "policyEpoch": 0,
                "admissionSequence": 7
            })),
            None,
        );
        seed_session(&conn, "ready", None, "codex");
        seed_turn(&conn, "turn-resumed", "completed");

        usage_limit_provider_turn_ended(&conn, "t", "turn-resumed", "completed");
        assert_eq!(recovery(&conn), Value::Null);
        assert_eq!(source(&conn)["turnId"], json!("turn-resumed"));
        assert_eq!(event_count(&conn), 1);
        let meta = event_payloads(&conn, "thread.meta-updated");
        assert_eq!(meta[0].get("usageLimitRecovery"), Some(&Value::Null));

        usage_limit_provider_turn_ended(&conn, "t", "turn-resumed", "completed");
        assert_eq!(event_count(&conn), 1);

        seed_thread_replacement(&conn, json!({
            "id": "replacement",
            "state": "resuming",
            "turnId": "turn-limit",
            "resumedTurnId": "turn-other",
            "bindingKey": "binding",
            "policyEpoch": 0
        }));
        usage_limit_provider_turn_ended(&conn, "t", "turn-resumed", "completed");
        assert_eq!(recovery(&conn)["id"], json!("replacement"));
        assert_eq!(event_count(&conn), 1);

        seed_thread_replacement(&conn, json!({
            "id": "waiting",
            "state": "waiting",
            "turnId": "turn-limit",
            "bindingKey": "binding",
            "policyEpoch": 0
        }));
        usage_limit_provider_turn_ended(&conn, "t", "turn-resumed", "completed");
        assert_eq!(recovery(&conn)["state"], json!("waiting"));
        assert_eq!(event_count(&conn), 1);
    }

    fn seed_thread_replacement(conn: &Connection, recovery: Value) {
        conn.execute(
            "UPDATE projection_threads SET usage_limit_recovery_json = ?1 WHERE thread_id = 't'",
            params![recovery.to_string()],
        )
        .unwrap();
    }

    #[test]
    fn turn_end_cancel_settles_owned_resuming_recovery() {
        let conn = lifecycle_conn();
        seed_thread(
            &conn,
            Some(&json!({
                "id": "r1",
                "state": "resuming",
                "turnId": "turn-limit",
                "resumedTurnId": "turn-resumed",
                "bindingKey": "binding",
                "policyEpoch": 0
            })),
            Some(&json!({
                "turnId": "turn-resumed",
                "bindingKey": "binding",
                "policyEpoch": 0
            })),
            None,
        );
        seed_session(&conn, "error", None, "codex");
        seed_turn(&conn, "turn-resumed", "error");

        usage_limit_provider_turn_ended(&conn, "t", "turn-resumed", "error");
        assert_eq!(recovery(&conn), Value::Null);
        assert_eq!(source(&conn), Value::Null);
        let cancelled_turn: Option<String> = conn
            .query_row(
                "SELECT usage_limit_recovery_cancelled_turn_id FROM projection_threads \
                 WHERE thread_id = 't'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cancelled_turn.as_deref(), Some("turn-resumed"));
        let cancelled_at: Option<String> = conn
            .query_row(
                "SELECT usage_limit_recovery_cancelled_at FROM projection_threads \
                 WHERE thread_id = 't'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(cancelled_at.is_some());
        assert_eq!(event_count(&conn), 1);

        seed_thread_replacement(&conn, json!({
            "id": "waiting",
            "state": "waiting",
            "turnId": "turn-limit",
            "bindingKey": "binding",
            "policyEpoch": 0
        }));
        usage_limit_provider_turn_ended(&conn, "t", "turn-resumed", "error");
        assert_eq!(recovery(&conn)["state"], json!("waiting"));
        assert_eq!(event_count(&conn), 1);
    }

    #[test]
    fn stop_after_admission_emits_cancel_turn_and_skips_started() {
        let conn = lifecycle_conn();
        seed_thread(
            &conn,
            Some(&json!({
                "id": "r1",
                "state": "resuming",
                "turnId": "turn-limit",
                "bindingKey": "binding",
                "policyEpoch": 0
            })),
            Some(&json!({
                "turnId": "pending:7",
                "bindingKey": "admission",
                "admissionSequence": 7,
                "policyEpoch": 0
            })),
            None,
        );
        seed_session(&conn, "running", Some("turn-1"), "codex");
        seed_turn(&conn, "turn-1", "running");
        seed_event(
            &conn,
            8,
            "thread.turn-interrupt-requested",
            &json!({"threadId":"t","turnId":"other-turn"}),
        );
        assert!(!has_thread_stop_after(&conn, "t", 7, Some("turn-1")));
        assert!(has_thread_stop_after(&conn, "t", 7, None));
        seed_event(
            &conn,
            9,
            "thread.turn-interrupt-requested",
            &json!({"threadId":"t"}),
        );
        assert!(has_thread_stop_after(&conn, "t", 7, Some("turn-1")));

        assert!(matches!(
            usage_limit_provider_turn_started_inner(&conn, "t", "turn-1", true, 0),
            UsageLimitTurnStart::Fenced
        ));
        assert_eq!(recovery(&conn), Value::Null);
        assert_eq!(source(&conn)["turnId"], json!("pending:7"));
        let cancelled_turn: Option<String> = conn
            .query_row(
                "SELECT usage_limit_recovery_cancelled_turn_id FROM projection_threads \
                 WHERE thread_id = 't'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cancelled_turn.as_deref(), Some("turn-1"));
        let session_status: String = conn
            .query_row(
                "SELECT status FROM projection_thread_sessions WHERE thread_id = 't'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(session_status, "interrupted");
        let turn_state: String = conn
            .query_row(
                "SELECT state FROM projection_turns WHERE thread_id = 't' AND turn_id = 'turn-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(turn_state, "interrupted");
        let meta = event_payloads(&conn, "thread.meta-updated");
        let cancel = meta
            .iter()
            .find(|payload| payload.get("usageLimitRecoveryCancelledTurnId").is_some())
            .expect("cancel-turn metadata event");
        assert_eq!(
            cancel.get("usageLimitRecoveryCancelledTurnId"),
            Some(&json!("turn-1"))
        );
        assert_eq!(cancel.get("usageLimitRecovery"), Some(&Value::Null));
        assert!(cancel.get("goalPausedAt").is_none());
    }

    #[test]
    fn stop_fence_plan_keeps_foreign_and_delegation_targets() {
        let conn = lifecycle_conn();
        seed_thread(
            &conn,
            Some(&json!({
                "id": "r1",
                "state": "waiting",
                "turnId": "turn-limit",
                "bindingKey": "binding",
                "policyEpoch": 0
            })),
            Some(&json!({
                "turnId": "pending:7",
                "bindingKey": "admission",
                "admissionSequence": 7,
                "policyEpoch": 0
            })),
            None,
        );
        seed_session(&conn, "running", Some("turn-live"), "codex");
        seed_turn(&conn, "turn-live", "running");

        let now = "2026-01-02T00:00:00.000Z";
        let fence = plan_usage_limit_stop_fence(
            &conn,
            "t",
            "stop-active",
            Some("turn-live"),
            true,
            now,
        )
        .unwrap()
        .expect("live target fences");
        assert!(fence.recovery_present);
        assert_eq!(fence.cancelled_at, now);
        assert_eq!(fence.cancelled_turn_id.as_deref(), Some("turn-live"));

        assert!(plan_usage_limit_stop_fence(
            &conn,
            "t",
            "stop-stale",
            Some("turn-other"),
            true,
            now,
        )
        .unwrap()
        .is_none());
        assert!(plan_usage_limit_stop_fence(
            &conn,
            "t",
            "mates:exact-turn-stop:t:turn-live:1",
            Some("turn-live"),
            true,
            now,
        )
        .unwrap()
        .is_none());

        let stop_fence = plan_usage_limit_stop_fence(&conn, "t", "session-stop", None, false, now)
            .unwrap()
            .expect("session stop fences");
        assert_eq!(stop_fence.cancelled_turn_id.as_deref(), Some("turn-live"));

        conn.execute(
            "UPDATE projection_threads SET usage_limit_recovery_json = NULL, \
                    usage_limit_recovery_source_json = NULL WHERE thread_id = 't'",
            [],
        )
        .unwrap();
        let plain_fence =
            plan_usage_limit_stop_fence(&conn, "t", "session-stop-plain", None, false, now)
                .unwrap()
                .expect("plain stop still fences");
        assert!(!plain_fence.recovery_present);
        assert_eq!(
            plain_fence.cancelled_turn_id.as_deref(),
            Some("turn-live")
        );
    }
