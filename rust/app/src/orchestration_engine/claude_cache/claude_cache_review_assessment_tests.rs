use super::super::store_transient_claude_environment;
use super::*;

fn observation(now_ms: i64, idle_seconds: i64, context_tokens: f64) -> Value {
    let last = crate::todo::iso_from_ms(now_ms - idle_seconds * 1_000);
    json!({
        "nativeSessionId": "session",
        "lifecycleGeneration": 1,
        "model": "claude-opus-5",
        "observedAt": crate::todo::iso_from_ms(now_ms),
        "contextTokens": context_tokens,
        "lastResponseAt": last,
        "cacheReferenceAt": last,
        "ttlSeconds": 3600,
        "partialTtlSeconds": 300,
        "state": "unknown",
        "source": "request-usage",
    })
}

#[test]
fn cache_review_requires_confirmation_at_upstream_boundaries() {
    let now = 1_800_000_000_000;
    let (state, idle, required) = assess_claude_cache(&observation(now, 70 * 60, 100_000.0), now);
    assert_eq!(idle, Some(70 * 60));
    assert!(required);
    assert_eq!(state, "likely-expired");
}

#[test]
fn cache_review_warm_cache_still_requires_user_choice_when_large_and_idle() {
    let now = 1_800_000_000_000;
    let (state, _, required) = assess_claude_cache(&observation(now, 70 * 60, 100_000.0), now + 3_600_000);
    assert_eq!(state, "likely-expired");
    assert!(required);
    let mut warm_observation = observation(now, 70 * 60, 100_000.0);
    warm_observation["ttlSeconds"] = json!(7_200);
    warm_observation.as_object_mut().unwrap().remove("partialTtlSeconds");
    let (state, _, required) = assess_claude_cache(&warm_observation, now);
    assert_eq!(state, "likely-warm");
    assert!(required);
}

#[test]
fn cache_review_ignores_small_or_fresh_sessions() {
    let now = 1_800_000_000_000;
    assert!(!assess_claude_cache(&observation(now, 70 * 60, 99_999.0), now).2);
    assert!(!assess_claude_cache(&observation(now, 69 * 60, 100_000.0), now).2);
}

#[test]
fn cache_review_source_created_at_requires_a_nonempty_string() {
    let source = json!({"createdAt":"2026-01-01T00:00:00.000Z"});
    assert_eq!(
        claude_cache_source_created_at(Some(&source)).as_deref(),
        Some("2026-01-01T00:00:00.000Z")
    );
    let blank = json!({"createdAt":"  "});
    assert_eq!(claude_cache_source_created_at(Some(&blank)), None);
    assert_eq!(claude_cache_source_created_at(None), None);
}

#[test]
fn cache_recovery_interrupted_turn_fence_skips_compaction_controls() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE projection_turns (
           thread_id TEXT, turn_id TEXT, pending_message_id TEXT, state TEXT,
           rowid INTEGER PRIMARY KEY
         );",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_turns (thread_id,turn_id,pending_message_id,state)
         VALUES ('t','turn','m1','interrupted')",
        [],
    )
    .unwrap();
    assert!(!cache_reviewed_interrupted_turn(&conn, "t"));
    conn.execute(
        "INSERT INTO projection_turns (thread_id,turn_id,pending_message_id,state)
         VALUES ('t','compact','claude-cache-compaction:compact','interrupted')",
        [],
    )
    .unwrap();
    assert!(cache_reviewed_interrupted_turn(&conn, "t"));
}

#[test]
fn cache_recovery_journal_fence_reads_latest_set_event() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE orchestration_events (
           stream_id TEXT, event_type TEXT, payload_json TEXT
         );",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO orchestration_events VALUES ('t','thread.claude-cache-set',?1)",
        [r#"{"threadId":"t","review":{"reviewId":"r","status":"responding"}}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO orchestration_events VALUES ('t','thread.claude-cache-set',?1)",
        [r#"{"threadId":"t","review":{"reviewId":"r","status":"compacting","compactionTurnId":"ct"}}"#],
    )
    .unwrap();
    let latest = latest_claude_cache_review_journal(&conn, "t")
        .flatten()
        .unwrap();
    assert_eq!(
        latest.get("status").and_then(Value::as_str),
        Some("compacting")
    );
    conn.execute(
        "INSERT INTO orchestration_events VALUES ('t','thread.claude-cache-set',?1)",
        [r#"{"threadId":"t","review":null}"#],
    )
    .unwrap();
    assert_eq!(latest_claude_cache_review_journal(&conn, "t"), Some(None));
}

#[test]
fn cache_recovery_held_turn_reads_the_latest_binding() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE projection_turns (
           rowid INTEGER PRIMARY KEY, thread_id TEXT, turn_id TEXT,
           pending_message_id TEXT, state TEXT
         );",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_turns (thread_id,turn_id,pending_message_id,state)
         VALUES ('t',NULL,'m','pending')",
        [],
    )
    .unwrap();
    assert_eq!(
        claude_cache_held_turn(&conn, "t", "m"),
        Some((None, "pending".to_string()))
    );
    conn.execute(
        "INSERT INTO projection_turns (thread_id,turn_id,pending_message_id,state)
         VALUES ('t','bound','m','running')",
        [],
    )
    .unwrap();
    assert_eq!(
        claude_cache_held_turn(&conn, "t", "m"),
        Some((Some("bound".to_string()), "running".to_string()))
    );
}

#[test]
fn cache_compaction_context_requires_the_consented_observation() {
    let now = 1_800_000_000_000;
    let left = observation(now, 70 * 60, 100_000.0);
    assert!(same_claude_cache_context(&left, &left));
    let mut newer_same_context = left.clone();
    newer_same_context["observedAt"] = json!(crate::todo::iso_from_ms(now + 60_000));
    assert!(same_claude_cache_context(&left, &newer_same_context));
    let mut integer_context_tokens = left.clone();
    integer_context_tokens["contextTokens"] = json!(100_000);
    assert!(same_claude_cache_context(&left, &integer_context_tokens));
    let mut changed = left.clone();
    changed["contextTokens"] = json!(100_001.0);
    assert!(!same_claude_cache_context(&left, &changed));
    let renewed = renew_claude_cache_review_id("claude-cache:event-1:uuid-1");
    assert!(renewed.starts_with("claude-cache:event-1:"));
    assert_ne!(renewed, "claude-cache:event-1:uuid-1");
}

#[test]
fn cache_compaction_cancel_fence_uses_events_after_the_response() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE orchestration_events (
           stream_id TEXT, event_type TEXT, payload_json TEXT
         );",
    )
    .unwrap();
    let review = json!({"sourceEventSequence": 1, "compactionResponseEventSequence": 2});
    conn.execute(
        "INSERT INTO orchestration_events VALUES ('t','thread.turn-interrupt-requested','{}')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO orchestration_events VALUES ('t','thread.claude-cache-response-requested','{}')",
        [],
    )
    .unwrap();
    assert!(!claude_cache_compaction_cancelled(&conn, "t", &review));
    conn.execute(
        "INSERT INTO orchestration_events VALUES ('t','thread.turn-interrupt-requested','{}')",
        [],
    )
    .unwrap();
    assert!(claude_cache_compaction_cancelled(&conn, "t", &review));
    let missing_response_sequence = json!({"sourceEventSequence": 1});
    assert!(!claude_cache_compaction_cancelled(
        &conn,
        "t",
        &missing_response_sequence
    ));
}

#[test]
fn cache_compaction_busy_includes_pending_interactions() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE projection_turns (
           thread_id TEXT, state TEXT
         );
         CREATE TABLE projection_threads (
           thread_id TEXT, pending_approval_count INTEGER, pending_user_input_count INTEGER
         );",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_threads VALUES ('t',0,0)",
        [],
    )
    .unwrap();
    assert!(!claude_cache_compaction_busy(&conn, "t"));
    conn.execute(
        "UPDATE projection_threads SET pending_user_input_count = 1 WHERE thread_id = 't'",
        [],
    )
    .unwrap();
    assert!(claude_cache_compaction_busy(&conn, "t"));
}

#[test]
fn cache_continue_busy_ignores_the_saved_send_intent() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE projection_turns (
           thread_id TEXT, turn_id TEXT, pending_message_id TEXT, state TEXT
         );
         CREATE TABLE projection_threads (
           thread_id TEXT, archived_at TEXT, sidechat_expired_at TEXT, deleted_at TEXT
         );",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_turns VALUES ('t',NULL,'m','pending')",
        [],
    )
    .unwrap();
    assert!(!claude_cache_live_turn_blocking_saved_send(&conn, "t", "m"));
    conn.execute(
        "INSERT INTO projection_turns VALUES ('t','foreign-turn',NULL,'running')",
        [],
    )
    .unwrap();
    assert!(claude_cache_live_turn_blocking_saved_send(&conn, "t", "m"));
    conn.execute(
        "INSERT INTO projection_threads VALUES ('t',NULL,NULL,NULL)",
        [],
    )
    .unwrap();
    assert!(!claude_cache_thread_unavailable(&conn, "t"));
    conn.execute(
        "UPDATE projection_threads SET archived_at = '2026-01-01T00:00:00.000Z' WHERE thread_id = 't'",
        [],
    )
    .unwrap();
    assert!(claude_cache_thread_unavailable(&conn, "t"));
}

#[test]
fn cache_continue_turn_overrides_come_from_the_source_event() {
    let source = json!({
        "modelSelection": {
            "provider": "claudeAgent",
            "instanceId": "claudeAgent",
            "model": "claude-opus-4-8",
            "options": {"effort": "high"}
        },
        "runtimeMode": "approval-required",
        "interactionMode": "plan",
        "providerOptions": {"claudeAgent": {"binaryPath": "claude-alt", "homePath": "~/claude-home", "permissionMode": "acceptEdits", "maxThinkingTokens": 4096, "enableArtifacts": true}}
    });
    let overrides = claude_cache_turn_overrides(Some(&source), false);
    assert_eq!(
        overrides
            .model_selection
            .as_ref()
            .and_then(|selection| selection.get("model"))
            .and_then(Value::as_str),
        Some("claude-opus-4-8")
    );
    assert_eq!(
        overrides
            .model_selection
            .as_ref()
            .and_then(|selection| selection.pointer("/options/effort"))
            .and_then(Value::as_str),
        Some("high")
    );
    assert_eq!(overrides.runtime_mode.as_deref(), Some("approval-required"));
    assert_eq!(overrides.binary_path.as_deref(), Some("claude-alt"));
    assert_eq!(overrides.home_path.as_deref(), Some("~/claude-home"));
    assert_eq!(overrides.interaction_mode.as_deref(), Some("plan"));
    assert_eq!(overrides.permission_mode.as_deref(), Some("acceptEdits"));
    assert_eq!(overrides.max_thinking_tokens, Some(4096));
    assert_eq!(overrides.enable_artifacts, Some(true));

    let empty = claude_cache_turn_overrides(Some(&json!({
        "modelSelection": null,
        "runtimeMode": "",
        "interactionMode": "  ",
        "providerOptions": {"claudeAgent": {"binaryPath": "  ", "homePath": "  ", "permissionMode": "  ", "maxThinkingTokens": -1, "enableArtifacts": "yes"}}
    })), false);
    assert!(empty.model_selection.is_none());
    assert!(empty.runtime_mode.is_none());
    assert!(empty.binary_path.is_none());
    assert!(empty.home_path.is_none());
    assert!(empty.interaction_mode.is_none());
    assert!(empty.permission_mode.is_none());
    assert!(empty.max_thinking_tokens.is_none());
    assert!(empty.enable_artifacts.is_none());
}

#[test]
fn cache_transient_environment_peeks_for_compaction_and_consumes_for_held_turn() {
    let key_suffix = uuid_v4();
    let thread_id = format!("thread-{key_suffix}");
    let message_id = format!("message-{key_suffix}");
    let environment = json!({"AWS_PROFILE": "cache-turn"});
    store_transient_claude_environment(&thread_id, &message_id, &environment);
    let source = json!({
        "threadId": thread_id,
        "messageId": message_id,
        "providerOptions": {"claudeAgent": {"environment": {}}}
    });

    let compaction = claude_cache_turn_overrides(Some(&source), false);
    assert_eq!(compaction.environment, Some(environment.clone()));
    assert_eq!(
        peek_transient_claude_environment(&thread_id, &message_id),
        Some(environment.clone()),
        "compaction preparation must not consume the environment needed by the held turn"
    );

    let held = claude_cache_turn_overrides(Some(&source), true);
    assert_eq!(held.environment, Some(environment));
    assert_eq!(peek_transient_claude_environment(&thread_id, &message_id), None);

    let recovered = claude_cache_turn_overrides(Some(&source), false);
    assert_eq!(
        recovered.environment,
        Some(json!({})),
        "after restart the redacted empty object remains an explicit isolation marker"
    );
}

#[test]
fn cache_compaction_source_and_message_validation_match_upstream() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE orchestration_events (
           stream_id TEXT, event_type TEXT, payload_json TEXT
         );
         CREATE TABLE projection_thread_messages (
           thread_id TEXT, message_id TEXT, text TEXT
         );",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO orchestration_events VALUES ('t','thread.turn-start-requested',?1)",
        params![r#"{"threadId":"t","messageId":"m"}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_thread_messages VALUES ('t','m','hello')",
        [],
    )
    .unwrap();
    let review = json!({"sourceEventSequence": 1, "messageId": "m"});
    assert!(claude_cache_source_event_valid(&conn, "t", &review));
    assert!(!claude_cache_compaction_message_unavailable(&conn, "t", &review));
    conn.execute(
        "UPDATE projection_thread_messages SET text = ' /compact please' WHERE message_id = 'm'",
        [],
    )
    .unwrap();
    assert!(claude_cache_compaction_message_unavailable(&conn, "t", &review));
    let wrong_message = json!({"sourceEventSequence": 1, "messageId": "other"});
    assert!(!claude_cache_source_event_valid(&conn, "t", &wrong_message));
}

#[test]
fn cache_review_rejects_impossible_clock_ordering() {
    let now = 1_800_000_000_000;
    let mut value = observation(now, 70 * 60, 100_000.0);
    value["observedAt"] = json!(crate::todo::iso_from_ms(now + 1_000));
    assert_eq!(assess_claude_cache(&value, now).0, "unknown");
    assert!(!assess_claude_cache(&value, now).2);
}
