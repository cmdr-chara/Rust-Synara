    use super::*;
    use std::path::PathBuf;
    use std::sync::MutexGuard;

    struct TestState {
        _guard: MutexGuard<'static, ()>,
        home: PathBuf,
        previous_home: Option<String>,
    }

    impl TestState {
        fn new(tag: &str) -> Self {
            let guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let previous_home = std::env::var("SYNARA_HOME").ok();
            let home = std::env::temp_dir().join(format!(
                "synara-usage-limit-stop-{}-{tag}-{}",
                std::process::id(),
                uuid_v4()
            ));
            let _ = std::fs::remove_dir_all(&home);
            std::fs::create_dir_all(&home).unwrap();
            unsafe {
                std::env::set_var("SYNARA_HOME", &home);
            }
            crate::migrations::run_state_migrations()
                .map_err(|error| error.0)
                .unwrap();
            Self {
                _guard: guard,
                home,
                previous_home,
            }
        }

        fn conn(&self) -> Connection {
            open_state_rw().map_err(|error| error.0).unwrap()
        }
    }

    impl Drop for TestState {
        fn drop(&mut self) {
            match &self.previous_home {
                Some(value) => unsafe {
                    std::env::set_var("SYNARA_HOME", value);
                },
                None => unsafe {
                    std::env::remove_var("SYNARA_HOME");
                },
            }
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    fn seed_stop_thread(conn: &Connection, recovery: Option<&Value>, source: Option<&Value>) {
        let now = iso_now_ms();
        conn.execute(
            "INSERT INTO projection_threads \
             (thread_id, project_id, title, model_selection_json, created_at, updated_at, \
              usage_limit_recovery_json, usage_limit_recovery_source_json) \
             VALUES ('t', 'p', 'T', ?1, ?2, ?2, ?3, ?4)",
            params![
                json!({"provider":"codex","model":"gpt-5-codex"}).to_string(),
                now,
                recovery.map(Value::to_string),
                source.map(Value::to_string),
            ],
        )
        .unwrap();
    }

    fn column(
        conn: &Connection,
        column: &str,
    ) -> Option<String> {
        conn.query_row(
            &format!("SELECT {column} FROM projection_threads WHERE thread_id = 't'"),
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn stop_commands_clear_owned_wait_and_record_cancellation_fence() {
        let state = TestState::new("stop-commands");
        let conn = state.conn();
        seed_stop_thread(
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
        );
        let now = iso_now_ms();
        conn.execute(
            "INSERT INTO projection_thread_sessions \
             (thread_id, status, active_turn_id, updated_at) \
             VALUES ('t', 'running', 'turn-live', ?1)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_turns \
             (thread_id, turn_id, state, requested_at, checkpoint_files_json) \
             VALUES ('t', 'turn-live', 'running', ?1, '[]')",
            params![now],
        )
        .unwrap();

        let mut interrupt = Map::new();
        interrupt.insert("type".into(), json!("thread.turn.interrupt"));
        interrupt.insert("commandId".into(), json!("stop-live"));
        interrupt.insert("threadId".into(), json!("t"));
        interrupt.insert("turnId".into(), json!("turn-live"));
        interrupt.insert("createdAt".into(), json!(iso_now_ms()));
        thread_simple(&interrupt, "thread.turn-interrupt-requested").unwrap();

        assert!(column(&conn, "usage_limit_recovery_json").is_none());
        assert_eq!(
            column(&conn, "usage_limit_recovery_cancelled_turn_id").as_deref(),
            Some("turn-live")
        );
        assert!(column(&conn, "usage_limit_recovery_cancelled_at").is_some());
        assert_eq!(
            column(&conn, "usage_limit_recovery_source_json")
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .and_then(|value| value.get("turnId").cloned()),
            Some(json!("pending:7"))
        );

        conn.execute("DELETE FROM projection_thread_sessions", [])
            .unwrap();
        conn.execute("DELETE FROM projection_turns", []).unwrap();
        conn.execute(
            "UPDATE projection_threads SET usage_limit_recovery_json = NULL, \
                    usage_limit_recovery_source_json = NULL, \
                    usage_limit_recovery_cancelled_at = NULL, \
                    usage_limit_recovery_cancelled_turn_id = NULL, latest_turn_id = NULL \
             WHERE thread_id = 't'",
            [],
        )
        .unwrap();

        let mut stop = Map::new();
        stop.insert("type".into(), json!("thread.session.stop"));
        stop.insert("commandId".into(), json!("stop-startup"));
        stop.insert("threadId".into(), json!("t"));
        stop.insert("createdAt".into(), json!(iso_now_ms()));
        session_stop(&stop).unwrap();

        assert!(column(&conn, "usage_limit_recovery_cancelled_at").is_some());
        assert!(column(&conn, "usage_limit_recovery_cancelled_turn_id").is_none());
        let stop_payload: String = conn
            .query_row(
                "SELECT payload_json FROM orchestration_events \
                 WHERE event_type = 'thread.session-stop-requested' \
                 ORDER BY sequence DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let stop_payload: Value = serde_json::from_str(&stop_payload).unwrap();
        assert!(stop_payload
            .get("usageLimitRecoveryCancelledAt")
            .is_some_and(|value| value.is_string()));
    }

    #[test]
    fn dropping_parked_resources_without_a_parked_process_keeps_live_interactions() {
        let state = TestState::new("parked-drop-no-process");
        let conn = state.conn();
        seed_stop_thread(&conn, None, None);
        let now = iso_now_ms();
        conn.execute(
            "INSERT INTO provider_session_runtime \
             (thread_id, provider_name, adapter_key, status, lifecycle_generation, last_seen_at) \
             VALUES ('t', 'codex', 'codex', 'running', 'generation-a', ?1)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_pending_interactions \
             (interaction_kind, request_id, thread_id, turn_id, lifecycle_generation, status, decision, response_command_id, response_requested_at, created_at, resolved_at) \
             VALUES ('approval', 'req-live', 't', NULL, 'generation-a', 'pending', NULL, NULL, NULL, ?1, NULL)",
            params![now],
        )
        .unwrap();

        drop_parked_provider_resources("t");

        let status: String = conn
            .query_row(
                "SELECT status FROM projection_pending_interactions WHERE request_id = 'req-live'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "pending");
        let runtime_status: String = conn
            .query_row(
                "SELECT status FROM provider_session_runtime WHERE thread_id = 't'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(runtime_status, "running");
    }
