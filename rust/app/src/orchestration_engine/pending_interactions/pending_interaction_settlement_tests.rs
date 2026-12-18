use super::super::{provider_turn_ended, replay_projection_event_with_command};
use super::*;

const CREATED: &str = "2026-07-14T12:00:00.000Z";

fn interaction_fixture() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(include_str!("../../../gate/schema.sql"))
        .unwrap();
    conn.execute(
        "INSERT INTO projection_threads \
         (thread_id, project_id, title, created_at, updated_at, runtime_mode) \
         VALUES ('t', 'p', 'Thread', ?1, ?1, 'approval-required')",
        params![CREATED],
    )
    .unwrap();
    conn
}

fn seed_row(
    conn: &Connection,
    interaction_kind: &str,
    request_id: &str,
    status: &str,
    lifecycle_generation: Option<&str>,
) {
    seed_row_on_turn(
        conn,
        interaction_kind,
        request_id,
        status,
        lifecycle_generation,
        Some("turn-1"),
    );
}

fn seed_row_on_turn(
    conn: &Connection,
    interaction_kind: &str,
    request_id: &str,
    status: &str,
    lifecycle_generation: Option<&str>,
    turn_id: Option<&str>,
) {
    upsert_pending_interaction_row(
        conn,
        &PendingInteractionRow {
            interaction_kind: interaction_kind.to_string(),
            request_id: request_id.to_string(),
            thread_id: "t".to_string(),
            turn_id: turn_id.map(str::to_string),
            lifecycle_generation: lifecycle_generation.map(str::to_string),
            status: status.to_string(),
            decision: None,
            response_command_id: None,
            response_requested_at: None,
            created_at: CREATED.to_string(),
            resolved_at: None,
        },
    )
    .unwrap();
}

fn seed_session_provider(conn: &Connection, provider_name: &str) {
    conn.execute(
        "INSERT INTO projection_thread_sessions \
         (thread_id, status, provider_name, active_turn_id, updated_at, runtime_mode) \
         VALUES ('t', 'running', ?1, NULL, ?2, 'approval-required')",
        params![provider_name, CREATED],
    )
    .unwrap();
}

fn seed_turn(conn: &Connection, turn_id: &str, completed_at: Option<&str>) {
    conn.execute(
        "INSERT INTO projection_turns \
         (thread_id, turn_id, state, requested_at, completed_at, checkpoint_files_json) \
         VALUES ('t', ?1, 'completed', ?2, ?3, '[]')",
        params![turn_id, CREATED, completed_at],
    )
    .unwrap();
}

fn row(conn: &Connection, interaction_kind: &str, request_id: &str) -> PendingInteractionRow {
    load_pending_interaction_row(conn, "t", interaction_kind, request_id)
        .unwrap()
        .unwrap()
}

fn counts(conn: &Connection) -> (i64, i64) {
    conn.query_row(
        "SELECT pending_approval_count, pending_user_input_count \
         FROM projection_threads WHERE thread_id = 't'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

fn activity(
    kind: &str,
    payload: Value,
    created_at: &str,
) -> Value {
    json!({
        "id": format!("activity-{kind}-{created_at}"),
        "tone": "info",
        "kind": kind,
        "summary": kind,
        "payload": payload,
        "turnId": null,
        "createdAt": created_at,
    })
}

#[test]
fn response_claim_marks_responding_and_reclaims_only_orphaned_claims() {
    let conn = interaction_fixture();
    seed_row(&conn, "approval", "req-1", "pending", Some("gen-a"));
    refresh_pending_interaction_shell_counts(&conn, "t", CREATED).unwrap();
    assert_eq!(counts(&conn), (1, 0));

    let outcome = claim_pending_interaction_response(
        &conn,
        "t",
        "approval",
        "req-1",
        Some("gen-a"),
        "cmd-1",
        Some("accept"),
        "2026-07-14T12:00:01.000Z",
        "2026-07-14T12:00:01.500Z",
    )
    .unwrap();
    assert_eq!(outcome, PendingResponseClaimOutcome::Claimed);
    let claimed = row(&conn, "approval", "req-1");
    assert_eq!(claimed.status, "responding");
    assert_eq!(claimed.decision.as_deref(), Some("accept"));
    assert_eq!(claimed.response_command_id.as_deref(), Some("cmd-1"));
    assert_eq!(
        claimed.response_requested_at.as_deref(),
        Some("2026-07-14T12:00:01.000Z")
    );
    assert_eq!(claimed.created_at, CREATED);
    assert_eq!(claimed.resolved_at, None);
    assert_eq!(counts(&conn), (0, 0));

    let duplicate = claim_pending_interaction_response(
        &conn,
        "t",
        "approval",
        "req-1",
        Some("gen-a"),
        "cmd-2",
        Some("decline"),
        "2026-07-14T12:00:02.000Z",
        "2026-07-14T12:00:02.500Z",
    )
    .unwrap();
    assert_eq!(duplicate, PendingResponseClaimOutcome::Duplicate);
    assert_eq!(
        row(&conn, "approval", "req-1").response_command_id.as_deref(),
        Some("cmd-1")
    );

    // Past the 30s reclaim grace, a new command may take over.
    let reclaimed = claim_pending_interaction_response(
        &conn,
        "t",
        "approval",
        "req-1",
        Some("gen-a"),
        "cmd-3",
        Some("decline"),
        "2026-07-14T12:00:32.000Z",
        "2026-07-14T12:00:32.500Z",
    )
    .unwrap();
    assert_eq!(reclaimed, PendingResponseClaimOutcome::Claimed);
    let updated = row(&conn, "approval", "req-1");
    assert_eq!(updated.response_command_id.as_deref(), Some("cmd-3"));
    assert_eq!(updated.decision.as_deref(), Some("decline"));
}

#[test]
fn failure_activities_distinguish_retryable_and_uncertain_states() {
    let conn = interaction_fixture();
    seed_row(&conn, "approval", "req-1", "pending", Some("gen-a"));
    claim_pending_interaction_response(
        &conn,
        "t",
        "approval",
        "req-1",
        Some("gen-a"),
        "cmd-1",
        Some("accept"),
        "2026-07-14T12:00:01.000Z",
        "2026-07-14T12:00:01.500Z",
    )
    .unwrap();

    settle_pending_interaction_from_activity(
        &conn,
        "t",
        &activity(
            "provider.approval.respond.failed",
            json!({
                "requestId": "req-1",
                "lifecycleGeneration": "gen-a",
                "responseCommandId": "cmd-1",
                "settlementStatus": "retryable",
                "detail": "No active provider session is bound to this thread.",
            }),
            "2026-07-14T12:00:03.000Z",
        ),
    )
    .unwrap();
    let retryable = row(&conn, "approval", "req-1");
    assert_eq!(retryable.status, "retryable");
    assert_eq!(retryable.response_command_id.as_deref(), Some("cmd-1"));
    assert_eq!(retryable.resolved_at, None);
    assert_eq!(counts(&conn), (1, 0));

    claim_pending_interaction_response(
        &conn,
        "t",
        "approval",
        "req-1",
        Some("gen-a"),
        "cmd-2",
        Some("decline"),
        "2026-07-14T12:00:04.000Z",
        "2026-07-14T12:00:04.500Z",
    )
    .unwrap();
    settle_pending_interaction_from_activity(
        &conn,
        "t",
        &activity(
            "provider.approval.respond.failed",
            json!({
                "requestId": "req-1",
                "lifecycleGeneration": "gen-a",
                "responseCommandId": "cmd-2",
                "settlementStatus": "uncertain",
                "detail": "Provider response delivery could not be confirmed.",
            }),
            "2026-07-14T12:00:05.000Z",
        ),
    )
    .unwrap();
    let uncertain = row(&conn, "approval", "req-1");
    assert_eq!(uncertain.status, "uncertain");
    assert_eq!(uncertain.response_command_id.as_deref(), Some("cmd-2"));
    assert_eq!(uncertain.resolved_at, None);
    assert_eq!(counts(&conn), (0, 0));

    claim_pending_interaction_response(
        &conn,
        "t",
        "approval",
        "req-1",
        Some("gen-a"),
        "cmd-3",
        Some("cancel"),
        "2026-07-14T12:00:06.000Z",
        "2026-07-14T12:00:06.500Z",
    )
    .unwrap();
    settle_pending_interaction_from_activity(
        &conn,
        "t",
        &activity(
            "provider.approval.respond.failed",
            json!({
                "requestId": "req-1",
                "responseCommandId": "cmd-other",
                "settlementStatus": "uncertain",
                "detail": "different command",
            }),
            "2026-07-14T12:00:07.000Z",
        ),
    )
    .unwrap();
    assert_eq!(row(&conn, "approval", "req-1").status, "responding");

    settle_pending_interaction_from_activity(
        &conn,
        "t",
        &activity(
            "provider.approval.respond.failed",
            json!({
                "requestId": "req-1",
                "lifecycleGeneration": "gen-a",
                "responseCommandId": "cmd-3",
                "detail": "Stale pending approval request: req-1. Restart the turn to continue.",
            }),
            "2026-07-14T12:00:08.000Z",
        ),
    )
    .unwrap();
    let confirmed = row(&conn, "approval", "req-1");
    assert_eq!(confirmed.status, "confirmed");
    assert_eq!(
        confirmed.resolved_at.as_deref(),
        Some("2026-07-14T12:00:08.000Z")
    );
    assert_eq!(confirmed.response_command_id.as_deref(), Some("cmd-3"));
    assert_eq!(counts(&conn), (0, 0));
}

#[test]
fn resolution_activities_retain_terminal_rows_and_response_identity() {
    let conn = interaction_fixture();
    seed_row(&conn, "approval", "req-approval", "pending", Some("gen-a"));
    claim_pending_interaction_response(
        &conn,
        "t",
        "approval",
        "req-approval",
        Some("gen-a"),
        "cmd-approval",
        Some("accept"),
        "2026-07-14T12:00:01.000Z",
        "2026-07-14T12:00:01.500Z",
    )
    .unwrap();
    settle_pending_interaction_from_activity(
        &conn,
        "t",
        &activity(
            "approval.resolved",
            json!({
                "requestId": "req-approval",
                "lifecycleGeneration": "gen-a",
                "decision": "accept",
            }),
            "2026-07-14T12:00:02.000Z",
        ),
    )
    .unwrap();
    let resolved = row(&conn, "approval", "req-approval");
    assert_eq!(resolved.status, "confirmed");
    assert_eq!(resolved.decision.as_deref(), Some("accept"));
    assert_eq!(
        resolved.response_command_id.as_deref(),
        Some("cmd-approval")
    );
    assert_eq!(
        resolved.response_requested_at.as_deref(),
        Some("2026-07-14T12:00:01.000Z")
    );
    assert_eq!(resolved.created_at, CREATED);
    assert_eq!(
        resolved.resolved_at.as_deref(),
        Some("2026-07-14T12:00:02.000Z")
    );

    settle_pending_interaction_from_activity(
        &conn,
        "t",
        &activity(
            "approval.resolved",
            json!({
                "requestId": "req-approval",
                "lifecycleGeneration": "gen-old",
                "decision": "decline",
            }),
            "2026-07-14T12:00:03.000Z",
        ),
    )
    .unwrap();
    assert_eq!(
        row(&conn, "approval", "req-approval").decision.as_deref(),
        Some("accept")
    );
}

#[test]
fn claim_failures_journal_provider_failure_activities() {
    let conn = interaction_fixture();
    seed_row(&conn, "userInput", "req-1", "pending", Some("gen-a"));

    let missing_generation = claim_pending_interaction_response(
        &conn,
        "t",
        "userInput",
        "req-1",
        None,
        "cmd-old",
        None,
        "2026-07-14T12:00:01.000Z",
        "2026-07-14T12:00:01.500Z",
    )
    .unwrap();
    let PendingResponseClaimOutcome::Unclaimable {
        detail,
        settlement_status,
    } = missing_generation
    else {
        panic!("expected unclaimable response");
    };
    assert_eq!(settlement_status, "retryable");
    assert_eq!(
        detail,
        "Refresh this thread before answering: the provider lifecycle generation is missing."
    );
    journal_pending_interaction_response_failure(
        &conn,
        "t",
        "userInput",
        "req-1",
        Some("cmd-old"),
        &detail,
        Some(settlement_status),
        None,
        "2026-07-14T12:00:01.500Z",
    )
    .unwrap();
    assert_eq!(row(&conn, "userInput", "req-1").status, "pending");

    let missing_row = claim_pending_interaction_response(
        &conn,
        "t",
        "approval",
        "req-missing",
        None,
        "cmd-missing",
        Some("accept"),
        "2026-07-14T12:00:02.000Z",
        "2026-07-14T12:00:02.500Z",
    )
    .unwrap();
    let PendingResponseClaimOutcome::Unclaimable {
        detail,
        settlement_status,
    } = missing_row
    else {
        panic!("expected unclaimable missing row");
    };
    assert_eq!(settlement_status, "uncertain");
    assert!(detail.starts_with("Stale pending approval request: req-missing."));
    journal_pending_interaction_response_failure(
        &conn,
        "t",
        "approval",
        "req-missing",
        Some("cmd-missing"),
        &detail,
        Some(settlement_status),
        None,
        "2026-07-14T12:00:02.500Z",
    )
    .unwrap();

    let failures: Vec<(String, String, String)> = conn
        .prepare(
            "SELECT kind, json_extract(payload_json, '$.responseCommandId'), \
                    json_extract(payload_json, '$.settlementStatus') \
             FROM projection_thread_activities \
             WHERE thread_id = 't' AND kind LIKE 'provider.%.respond.failed' \
             ORDER BY sequence",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        failures,
        vec![
            (
                "provider.user-input.respond.failed".to_string(),
                "cmd-old".to_string(),
                "retryable".to_string(),
            ),
            (
                "provider.approval.respond.failed".to_string(),
                "cmd-missing".to_string(),
                "uncertain".to_string(),
            ),
        ]
    );
    let journaled: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM orchestration_events \
             WHERE event_type = 'thread.activity-appended' \
               AND json_extract(payload_json, '$.activity.kind') LIKE 'provider.%.respond.failed'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    assert_eq!(journaled, 2);
}

#[test]
fn replay_applies_response_claim_and_generation_rules() {
    let conn = interaction_fixture();
    seed_row(&conn, "approval", "req-1", "pending", Some("gen-a"));

    let requested = activity(
        "approval.requested",
        json!({"requestId": "req-1", "lifecycleGeneration": "gen-b"}),
        "2026-07-14T12:00:05.000Z",
    );
    replay_projection_event_with_command(
        &conn,
        "thread.activity-appended",
        "t",
        &json!({"threadId": "t", "activity": requested}),
        1,
        "2026-07-14T12:00:05.000Z",
        None,
    )
    .unwrap();
    let reset = row(&conn, "approval", "req-1");
    assert_eq!(reset.status, "pending");
    assert_eq!(reset.lifecycle_generation.as_deref(), Some("gen-b"));
    assert_eq!(reset.created_at, "2026-07-14T12:00:05.000Z");

    replay_projection_event_with_command(
        &conn,
        "thread.approval-response-requested",
        "t",
        &json!({
            "threadId": "t",
            "requestId": "req-1",
            "decision": "accept",
            "lifecycleGeneration": "gen-b",
            "createdAt": "2026-07-14T12:00:06.000Z",
        }),
        2,
        "2026-07-14T12:00:06.000Z",
        Some("cmd-replay"),
    )
    .unwrap();
    let claimed = row(&conn, "approval", "req-1");
    assert_eq!(claimed.status, "responding");
    assert_eq!(claimed.response_command_id.as_deref(), Some("cmd-replay"));
    assert_eq!(
        claimed.response_requested_at.as_deref(),
        Some("2026-07-14T12:00:06.000Z")
    );
    assert_eq!(claimed.decision.as_deref(), Some("accept"));

    // Replaying the same generation request cannot reopen a responding row.
    let repeated = activity(
        "approval.requested",
        json!({"requestId": "req-1", "lifecycleGeneration": "gen-b"}),
        "2026-07-14T12:00:07.000Z",
    );
    replay_projection_event_with_command(
        &conn,
        "thread.activity-appended",
        "t",
        &json!({"threadId": "t", "activity": repeated}),
        3,
        "2026-07-14T12:00:07.000Z",
        None,
    )
    .unwrap();
    assert_eq!(row(&conn, "approval", "req-1").status, "responding");
}

#[test]
fn claimed_response_send_failures_journal_and_preserve_row_for_retry() {
    let conn = interaction_fixture();
    seed_row(&conn, "approval", "req-1", "pending", Some("gen-a"));
    journal_claimed_interaction_response_failure_with_conn(
        &conn,
        "t",
        "approval",
        "req-1",
        "write failed before claim",
        "uncertain",
        "2026-07-14T12:00:01.000Z",
    )
    .unwrap();
    let unclaimed_activities: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM projection_thread_activities \
             WHERE kind = 'provider.approval.respond.failed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(unclaimed_activities, 0);

    claim_pending_interaction_response(
        &conn,
        "t",
        "approval",
        "req-1",
        Some("gen-a"),
        "cmd-1",
        Some("accept"),
        "2026-07-14T12:00:01.000Z",
        "2026-07-14T12:00:01.500Z",
    )
    .unwrap();
    journal_claimed_interaction_response_failure_with_conn(
        &conn,
        "t",
        "approval",
        "req-1",
        "codex write: broken pipe",
        "uncertain",
        "2026-07-14T12:00:02.000Z",
    )
    .unwrap();
    let failed = row(&conn, "approval", "req-1");
    assert_eq!(failed.status, "uncertain");
    assert_eq!(failed.response_command_id.as_deref(), Some("cmd-1"));
    assert_eq!(failed.resolved_at, None);
    assert_eq!(counts(&conn), (0, 0));

    // Once settled away from `responding`, a repeated runner failure does
    // not append a duplicate activity for the old claim.
    journal_claimed_interaction_response_failure_with_conn(
        &conn,
        "t",
        "approval",
        "req-1",
        "second write failure",
        "uncertain",
        "2026-07-14T12:00:03.000Z",
    )
    .unwrap();
    let approvals: Vec<(String, String)> = conn
        .prepare(
            "SELECT json_extract(payload_json, '$.responseCommandId'), \
                    json_extract(payload_json, '$.settlementStatus') \
             FROM projection_thread_activities \
             WHERE kind = 'provider.approval.respond.failed' ORDER BY sequence",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        approvals,
        vec![("cmd-1".to_string(), "uncertain".to_string())]
    );

    seed_row(&conn, "userInput", "req-2", "pending", Some("gen-a"));
    claim_pending_interaction_response(
        &conn,
        "t",
        "userInput",
        "req-2",
        Some("gen-a"),
        "cmd-2",
        None,
        "2026-07-14T12:00:04.000Z",
        "2026-07-14T12:00:04.500Z",
    )
    .unwrap();
    journal_claimed_interaction_response_failure_with_conn(
        &conn,
        "t",
        "userInput",
        "req-2",
        "claude write: broken pipe",
        "retryable",
        "2026-07-14T12:00:05.000Z",
    )
    .unwrap();
    let user_input = row(&conn, "userInput", "req-2");
    assert_eq!(user_input.status, "retryable");
    assert_eq!(user_input.response_command_id.as_deref(), Some("cmd-2"));
    assert_eq!(counts(&conn), (0, 1));
    let (kind, cmd, settlement): (String, String, String) = conn
        .query_row(
            "SELECT kind, json_extract(payload_json, '$.responseCommandId'), \
                    json_extract(payload_json, '$.settlementStatus') \
             FROM projection_thread_activities \
             WHERE kind = 'provider.user-input.respond.failed'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(kind, "provider.user-input.respond.failed");
    assert_eq!(cmd, "cmd-2");
    assert_eq!(settlement, "retryable");
}

#[test]
fn claimed_response_write_helper_propagates_and_journals_only_claimed_rows() {
    let conn = interaction_fixture();
    let writes = std::cell::Cell::new(0);
    write_claimed_interaction_response_with_conn(
        &conn,
        "t",
        "approval",
        "req-missing",
        "uncertain",
        || {
            writes.set(writes.get() + 1);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(writes.get(), 1);

    seed_row(&conn, "approval", "req-early", "pending", Some("gen-a"));
    let error = write_claimed_interaction_response_with_conn(
        &conn,
        "t",
        "approval",
        "req-early",
        "uncertain",
        || Err(WsErr("early write: broken pipe".into(), None)),
    )
    .unwrap_err();
    assert_eq!(error.0, "early write: broken pipe");
    assert_eq!(row(&conn, "approval", "req-early").status, "pending");
    let failure_activities: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM projection_thread_activities \
             WHERE kind IN ('provider.approval.respond.failed', \
                            'provider.user-input.respond.failed')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(failure_activities, 0);

    claim_pending_interaction_response(
        &conn,
        "t",
        "approval",
        "req-early",
        Some("gen-a"),
        "cmd-early",
        Some("accept"),
        "2026-07-14T12:00:01.000Z",
        "2026-07-14T12:00:01.500Z",
    )
    .unwrap();
    let error = write_claimed_interaction_response_with_conn(
        &conn,
        "t",
        "approval",
        "req-early",
        "uncertain",
        || Err(WsErr("early write: broken pipe".into(), None)),
    )
    .unwrap_err();
    assert_eq!(error.0, "early write: broken pipe");
    let failed = row(&conn, "approval", "req-early");
    assert_eq!(failed.status, "uncertain");
    assert_eq!(failed.response_command_id.as_deref(), Some("cmd-early"));
    let failure_activities: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM projection_thread_activities \
             WHERE kind = 'provider.approval.respond.failed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(failure_activities, 1);

    let _ = write_claimed_interaction_response_with_conn(
        &conn,
        "t",
        "approval",
        "req-early",
        "uncertain",
        || Err(WsErr("late retry write: broken pipe".into(), None)),
    );
    let failure_activities: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM projection_thread_activities \
             WHERE kind = 'provider.approval.respond.failed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(failure_activities, 1);
}

#[test]
fn turn_end_settles_only_the_ended_turns_unanswerable_interactions() {
    let conn = interaction_fixture();
    seed_session_provider(&conn, "codex");
    seed_turn(&conn, "turn-1", Some("2026-07-14T12:00:05.000Z"));
    seed_turn(&conn, "turn-2", None);
    seed_row_on_turn(
        &conn,
        "approval",
        "req-ended",
        "pending",
        Some("gen-a"),
        Some("turn-1"),
    );
    seed_row_on_turn(
        &conn,
        "userInput",
        "req-live",
        "pending",
        Some("gen-a"),
        Some("turn-2"),
    );
    seed_row_on_turn(&conn, "userInput", "req-turnless", "retryable", None, None);
    refresh_pending_interaction_shell_counts(&conn, "t", CREATED).unwrap();
    assert_eq!(counts(&conn), (1, 2));

    let now = "2026-07-14T12:00:06.000Z";
    settle_pending_interactions_for_ended_turn(&conn, "t", "turn-1", now);

    let ended = row(&conn, "approval", "req-ended");
    assert_eq!(ended.status, "confirmed");
    assert_eq!(ended.resolved_at.as_deref(), Some(now));
    assert_eq!(row(&conn, "userInput", "req-live").status, "pending");
    assert_eq!(row(&conn, "userInput", "req-turnless").status, "retryable");
    assert_eq!(counts(&conn), (0, 2));

    conn.execute(
        "UPDATE projection_turns SET completed_at = ?1 WHERE turn_id = 'turn-2'",
        params![now],
    )
    .unwrap();
    settle_pending_interactions_for_ended_turn(&conn, "t", "turn-2", now);

    // The last live turn is gone, so its turn-less orphan is unanswerable too.
    assert_eq!(row(&conn, "userInput", "req-live").status, "confirmed");
    assert_eq!(row(&conn, "userInput", "req-turnless").status, "confirmed");
    assert_eq!(counts(&conn), (0, 0));

    let failures: Vec<String> = conn
        .prepare(
            "SELECT json_extract(payload_json, '$.detail') \
             FROM projection_thread_activities \
             WHERE kind LIKE 'provider.%.respond.failed' ORDER BY sequence",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(failures.len(), 3);
    assert!(failures[0].contains("Stale pending approval request: req-ended"));
    assert!(failures.iter().any(|detail| detail.contains("req-turnless")));
}

#[test]
fn turn_end_keeps_claude_background_interactions_answerable() {
    let conn = interaction_fixture();
    seed_session_provider(&conn, "claudeAgent");
    seed_turn(&conn, "turn-1", Some("2026-07-14T12:00:05.000Z"));
    seed_row(&conn, "approval", "req-claude-bg", "pending", Some("gen-a"));
    refresh_pending_interaction_shell_counts(&conn, "t", CREATED).unwrap();

    settle_pending_interactions_for_ended_turn(
        &conn,
        "t",
        "turn-1",
        "2026-07-14T12:00:06.000Z",
    );

    // Claude's live callback owner, not a foreground terminal event, settles it.
    assert_eq!(row(&conn, "approval", "req-claude-bg").status, "pending");
    assert_eq!(counts(&conn), (1, 0));
}

#[test]
fn turn_end_settlement_failure_activity_is_idempotent() {
    let conn = interaction_fixture();
    seed_session_provider(&conn, "codex");
    seed_turn(&conn, "turn-1", Some(CREATED));
    seed_row(&conn, "userInput", "req-uncertain", "uncertain", Some("gen-a"));
    refresh_pending_interaction_shell_counts(&conn, "t", CREATED).unwrap();

    let now = "2026-07-14T12:00:06.000Z";
    settle_pending_interactions_for_ended_turn(&conn, "t", "turn-1", now);
    assert_eq!(row(&conn, "userInput", "req-uncertain").status, "confirmed");
    settle_pending_interactions_for_ended_turn(
        &conn,
        "t",
        "turn-1",
        "2026-07-14T12:00:07.000Z",
    );
    let failure_activities: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM projection_thread_activities \
             WHERE kind = 'provider.user-input.respond.failed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(failure_activities, 1);
    assert_eq!(counts(&conn), (0, 0));
}

#[test]
fn provider_turn_ended_settles_turn_interactions() {
    let conn = interaction_fixture();
    seed_session_provider(&conn, "codex");
    seed_turn(&conn, "turn-1", Some(CREATED));
    seed_row(&conn, "approval", "req-wire", "responding", None);
    refresh_pending_interaction_shell_counts(&conn, "t", CREATED).unwrap();

    provider_turn_ended(&conn, "t", "turn-1", "interrupted");

    assert_eq!(row(&conn, "approval", "req-wire").status, "confirmed");
    assert_eq!(counts(&conn), (0, 0));
}

#[test]
fn session_start_settles_orphaned_interactions_and_rotates_generation() {
    let conn = interaction_fixture();
    conn.execute(
        "INSERT INTO provider_session_runtime \
         (thread_id, provider_name, adapter_key, status, lifecycle_generation, last_seen_at) \
         VALUES ('t', 'codex', 'codex', 'stopped', 'generation-before-restart', ?1)",
        params![CREATED],
    )
    .unwrap();
    seed_row_on_turn(
        &conn,
        "userInput",
        "req-pending",
        "pending",
        Some("generation-before-restart"),
        None,
    );
    seed_row_on_turn(
        &conn,
        "approval",
        "req-other-generation",
        "uncertain",
        Some("generation-older"),
        Some("turn-older"),
    );
    seed_row_on_turn(
        &conn,
        "approval",
        "req-confirmed",
        "confirmed",
        Some("generation-before-restart"),
        None,
    );
    refresh_pending_interaction_shell_counts(&conn, "t", CREATED).unwrap();
    assert_eq!(counts(&conn), (0, 1));

    let now = "2026-07-14T12:00:02.000Z";
    let generation =
        provider_session_started(&conn, "t", "codex", "approval-required", now).unwrap();
    assert_ne!(generation, "generation-before-restart");
    assert_eq!(
        current_provider_lifecycle_generation(&conn, "t").as_deref(),
        Some(generation.as_str())
    );

    assert_eq!(row(&conn, "userInput", "req-pending").status, "confirmed");
    assert_eq!(
        row(&conn, "approval", "req-other-generation").status,
        "confirmed"
    );
    assert_eq!(row(&conn, "approval", "req-confirmed").status, "confirmed");
    assert_eq!(row(&conn, "approval", "req-confirmed").resolved_at, None);
    assert_eq!(counts(&conn), (0, 0));

    let failures: Vec<(String, Option<String>)> = conn
        .prepare(
            "SELECT json_extract(payload_json, '$.requestId'), \
                    json_extract(payload_json, '$.lifecycleGeneration') \
             FROM projection_thread_activities \
             WHERE kind LIKE 'provider.%.respond.failed' ORDER BY sequence",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(failures.len(), 2);
    assert!(failures.contains(&(
        "req-pending".to_string(),
        Some("generation-before-restart".to_string())
    )));
    assert!(failures.contains(&(
        "req-other-generation".to_string(),
        Some("generation-older".to_string())
    )));

    // Re-ingesting another session start must not duplicate settlements.
    let next_generation =
        provider_session_started(&conn, "t", "codex", "approval-required", now).unwrap();
    assert_ne!(next_generation, generation);
    let failures_after: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM projection_thread_activities \
             WHERE kind LIKE 'provider.%.respond.failed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(failures_after, 2);
}

#[test]
fn session_exit_settles_only_the_exited_lifecycle_generation() {
    let conn = interaction_fixture();
    conn.execute(
        "INSERT INTO provider_session_runtime \
         (thread_id, provider_name, adapter_key, status, lifecycle_generation, last_seen_at) \
         VALUES ('t', 'codex', 'codex', 'running', 'generation-a', ?1)",
        params![CREATED],
    )
    .unwrap();
    seed_row_on_turn(
        &conn,
        "userInput",
        "req-exit-turn-1",
        "pending",
        Some("generation-a"),
        Some("turn-1"),
    );
    seed_row_on_turn(
        &conn,
        "approval",
        "req-exit-turn-2",
        "pending",
        Some("generation-a"),
        Some("turn-2"),
    );
    seed_row_on_turn(
        &conn,
        "userInput",
        "req-other-live",
        "pending",
        Some("generation-b"),
        Some("turn-3"),
    );
    seed_row_on_turn(&conn, "approval", "req-legacy", "pending", None, Some("turn-4"));
    refresh_pending_interaction_shell_counts(&conn, "t", CREATED).unwrap();
    assert_eq!(counts(&conn), (2, 2));

    let now = "2026-07-14T12:00:03.000Z";
    provider_session_exited(&conn, "t", Some("generation-a"), now);

    assert_eq!(row(&conn, "userInput", "req-exit-turn-1").status, "confirmed");
    assert_eq!(row(&conn, "approval", "req-exit-turn-2").status, "confirmed");
    assert_eq!(row(&conn, "userInput", "req-other-live").status, "pending");
    assert_eq!(row(&conn, "approval", "req-legacy").status, "pending");
    assert_eq!(counts(&conn), (1, 1));
    let runtime_status: String = conn
        .query_row(
            "SELECT status FROM provider_session_runtime WHERE thread_id = 't'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(runtime_status, "stopped");

    let failure_generations: Vec<Option<String>> = conn
        .prepare(
            "SELECT json_extract(payload_json, '$.lifecycleGeneration') \
             FROM projection_thread_activities \
             WHERE kind LIKE 'provider.%.respond.failed' ORDER BY sequence",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        failure_generations,
        vec![
            Some("generation-a".to_string()),
            Some("generation-a".to_string())
        ]
    );

    provider_session_exited(&conn, "t", Some("generation-b"), now);
    assert_eq!(row(&conn, "userInput", "req-other-live").status, "confirmed");
    assert_eq!(row(&conn, "approval", "req-legacy").status, "pending");

    provider_session_exited(&conn, "t", None, now);
    assert_eq!(row(&conn, "approval", "req-legacy").status, "confirmed");
    assert_eq!(counts(&conn), (0, 0));
}

#[test]
fn parked_session_exit_stays_scoped_to_its_generation_after_rotation() {
    let conn = interaction_fixture();
    conn.execute(
        "INSERT INTO provider_session_runtime \
         (thread_id, provider_name, adapter_key, status, lifecycle_generation, last_seen_at) \
         VALUES ('t', 'claudeAgent', 'claudeAgent', 'running', 'generation-b', ?1)",
        params![CREATED],
    )
    .unwrap();
    seed_row_on_turn(
        &conn,
        "approval",
        "req-stale-parked",
        "pending",
        Some("generation-a"),
        None,
    );
    seed_row_on_turn(
        &conn,
        "userInput",
        "req-live-newer",
        "pending",
        Some("generation-b"),
        Some("turn-live"),
    );
    refresh_pending_interaction_shell_counts(&conn, "t", CREATED).unwrap();

    let now = "2026-07-14T12:00:03.000Z";
    provider_session_exited(&conn, "t", Some("generation-a"), now);

    assert_eq!(row(&conn, "approval", "req-stale-parked").status, "confirmed");
    assert_eq!(row(&conn, "userInput", "req-live-newer").status, "pending");
    assert_eq!(counts(&conn), (0, 1));
    let runtime: (String, Option<String>) = conn
        .query_row(
            "SELECT status, lifecycle_generation FROM provider_session_runtime WHERE thread_id = 't'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        runtime,
        ("running".to_string(), Some("generation-b".to_string()))
    );
}
