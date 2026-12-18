use super::*;

fn chunk_fixture() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(include_str!("../../gate/schema.sql"))
        .unwrap();
    conn.execute(
        "INSERT INTO projection_threads \
         (thread_id, project_id, title, created_at, updated_at) \
         VALUES ('t', 'p', 'Thread', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        [],
    )
    .unwrap();
    conn
}

fn delta_payload(
    message_id: &str,
    text: &str,
    created_at: &str,
    updated_at: &str,
    segment: Option<(i64, &str)>,
) -> Value {
    let mut payload = json!({
        "threadId": "t",
        "messageId": message_id,
        "role": "assistant",
        "text": text,
        "streaming": true,
        "source": "native",
        "createdAt": created_at,
        "updatedAt": updated_at,
    });
    if let Some((sequence, started_at)) = segment {
        payload["segmentSequence"] = json!(sequence);
        payload["segmentStartedAt"] = json!(started_at);
    }
    payload
}

fn complete_payload(message_id: &str, text: &str, created_at: &str, updated_at: &str) -> Value {
    json!({
        "threadId": "t",
        "messageId": message_id,
        "role": "assistant",
        "text": text,
        "streaming": false,
        "source": "native",
        "createdAt": created_at,
        "updatedAt": updated_at,
    })
}

fn message_row(
    conn: &Connection,
    message_id: &str,
) -> (String, i64, Option<i64>, i64, Option<String>) {
    conn.query_row(
        "SELECT text, is_streaming, sequence, text_event_sequence, text_json \
         FROM projection_thread_messages WHERE thread_id = 't' AND message_id = ?1",
        params![message_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )
    .unwrap()
}

fn chunk_rows(conn: &Connection, message_id: &str) -> Vec<(i64, Option<i64>, String, String)> {
    let mut stmt = conn
        .prepare(
            "SELECT event_sequence, segment_sequence, text_json, updated_at \
             FROM message_text_chunks \
             WHERE thread_id = 't' AND message_id = ?1 ORDER BY event_sequence",
        )
        .unwrap();
    let rows = stmt
        .query_map(params![message_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .unwrap();
    rows.map(Result::unwrap).collect()
}

fn segment_rows(
    conn: &Connection,
    message_id: &str,
) -> Vec<(i64, String, String, String, Option<String>)> {
    let mut stmt = conn
        .prepare(
            "SELECT sequence, started_at, ended_at, text, text_json \
             FROM message_text_segments \
             WHERE thread_id = 't' AND message_id = ?1 ORDER BY sequence",
        )
        .unwrap();
    let rows = stmt
        .query_map(params![message_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap();
    rows.map(Result::unwrap).collect()
}

#[test]
fn streaming_deltas_persist_chunks_and_settle_into_full_text() {
    let conn = chunk_fixture();
    let first = delta_payload("m", "Hel", "s1", "u1", None);
    let second = delta_payload("m", "lo", "s2", "u2", None);
    project_message_sent(&conn, "t", &first, 1).unwrap();
    project_message_sent(&conn, "t", &second, 2).unwrap();

    let (text, streaming, sequence, text_sequence, text_json) = message_row(&conn, "m");
    assert_eq!(text, "");
    assert_eq!(streaming, 1);
    assert_eq!(sequence, Some(1));
    assert_eq!(text_sequence, 2);
    assert_eq!(text_json, None);
    assert_eq!(
        chunk_rows(&conn, "m"),
        vec![
            (1, Some(1), "\"Hel\"".into(), "u1".into()),
            (2, Some(1), "\"lo\"".into(), "u2".into()),
        ]
    );
    assert_eq!(
        segment_rows(&conn, "m"),
        vec![(1, "s1".into(), "u1".into(), String::new(), None)]
    );
    assert_eq!(load_message_text(&conn, "t", "m"), Some("Hello".into()));

    let complete = json!({
        "threadId": "t",
        "messageId": "m",
        "role": "assistant",
        "text": "Hello",
        "streaming": false,
        "source": "native",
        "createdAt": "s3",
        "updatedAt": "u3",
    });
    project_message_sent(&conn, "t", &complete, 3).unwrap();
    let (text, streaming, sequence, text_sequence, text_json) = message_row(&conn, "m");
    assert_eq!(text, "Hello");
    assert_eq!(streaming, 0);
    assert_eq!(sequence, Some(1));
    assert_eq!(text_sequence, 3);
    assert_eq!(text_json, None);
    assert!(chunk_rows(&conn, "m").is_empty());
    assert!(segment_rows(&conn, "m").is_empty());

    // Retained-history / duplicate replay of an older delta is rejected.
    project_message_sent(&conn, "t", &first, 1).unwrap();
    assert_eq!(message_row(&conn, "m").0, "Hello");
    assert!(chunk_rows(&conn, "m").is_empty());
}

#[test]
fn multi_segment_streams_materialize_on_matching_settlement() {
    let conn = chunk_fixture();
    let first = delta_payload("m", "first", "s1", "u1", Some((101, "seg1")));
    let second = delta_payload("m", " second", "s2", "u2", Some((303, "seg2")));
    project_message_sent(&conn, "t", &first, 1).unwrap();
    project_message_sent(&conn, "t", &second, 2).unwrap();
    assert_eq!(
        chunk_rows(&conn, "m")
            .into_iter()
            .map(|row| (row.0, row.1))
            .collect::<Vec<_>>(),
        vec![(1, Some(101)), (2, Some(303))]
    );
    assert_eq!(segment_rows(&conn, "m").len(), 2);

    let complete = complete_payload("m", "first second", "s3", "u3");
    project_message_sent(&conn, "t", &complete, 3).unwrap();
    let (text, streaming, _, text_sequence, text_json) = message_row(&conn, "m");
    assert_eq!(text, "first second");
    assert_eq!(streaming, 0);
    assert_eq!(text_sequence, 3);
    assert_eq!(text_json, None);
    assert!(chunk_rows(&conn, "m").is_empty());
    assert_eq!(
        segment_rows(&conn, "m"),
        vec![
            (101, "seg1".into(), "u1".into(), "first".into(), None),
            (303, "seg2".into(), "u3".into(), " second".into(), None),
        ]
    );
}

#[test]
fn explicit_replacement_drops_segments_and_chunks_without_duplication() {
    let conn = chunk_fixture();
    let first = delta_payload("m", "first", "s1", "u1", Some((101, "seg1")));
    let second = delta_payload("m", " second", "s2", "u2", Some((303, "seg2")));
    project_message_sent(&conn, "t", &first, 1).unwrap();
    project_message_sent(&conn, "t", &second, 2).unwrap();

    let complete = complete_payload("m", "edited response", "s3", "u3");
    project_message_sent(&conn, "t", &complete, 3).unwrap();
    let (text, streaming, _, text_sequence, _) = message_row(&conn, "m");
    assert_eq!(text, "edited response");
    assert_eq!(streaming, 0);
    assert_eq!(text_sequence, 3);
    assert!(chunk_rows(&conn, "m").is_empty());
    assert!(segment_rows(&conn, "m").is_empty());

    // Duplicate completion and stale deltas are no-ops.
    project_message_sent(&conn, "t", &complete, 3).unwrap();
    project_message_sent(&conn, "t", &first, 1).unwrap();
    project_message_sent(&conn, "t", &second, 2).unwrap();
    assert_eq!(message_row(&conn, "m").0, "edited response");
    assert!(chunk_rows(&conn, "m").is_empty());
}

#[test]
fn repeated_segment_boundary_detaches_old_chunks_and_encodes_nul_text() {
    let conn = chunk_fixture();
    let first = delta_payload("m", "old\0", "s1", "u1", Some((7, "seg1")));
    project_message_sent(&conn, "t", &first, 4).unwrap();
    let repeated = json!({
        "threadId": "t",
        "messageId": "m",
        "role": "assistant",
        "text": "new",
        "streaming": true,
        "source": "native",
        "segmentSequence": 7,
        "segmentStartedAt": "s5",
        "createdAt": "s5",
        "updatedAt": "u5",
    });
    project_message_sent(&conn, "t", &repeated, 5).unwrap();
    let chunks = chunk_rows(&conn, "m");
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0].0, 4);
    assert_eq!(chunks[0].1, None);
    assert_eq!(chunks[1].1, Some(7));
    assert_eq!(chunks[0].2, serde_json::to_string("old\0").unwrap());
    assert_eq!(
        segment_rows(&conn, "m"),
        vec![(7, "s5".into(), "u5".into(), String::new(), None)]
    );
    assert_eq!(load_message_text(&conn, "t", "m"), Some("old\0new".into()));

    let complete = complete_payload("m", "old\0new", "s6", "u6");
    project_message_sent(&conn, "t", &complete, 6).unwrap();
    let (text, _, _, _, text_json) = message_row(&conn, "m");
    assert_eq!(text, "old\0new");
    assert_eq!(
        text_json.and_then(|raw| decode_json_string(&raw)),
        Some("old\0new".into())
    );
    assert!(chunk_rows(&conn, "m").is_empty());
}

#[test]
fn resumed_legacy_streaming_prefix_moves_to_first_chunk_once() {
    let conn = chunk_fixture();
    conn.execute(
        "INSERT INTO projection_thread_messages \
         (message_id, thread_id, role, text, is_streaming, created_at, updated_at, \
          source, text_event_sequence) \
         VALUES ('m', 't', 'assistant', 'legacy ', 1, 's0', 'u0', 'native', 0)",
        [],
    )
    .unwrap();
    project_message_sent(
        &conn,
        "t",
        &delta_payload("m", "continued", "s1", "u1", None),
        5,
    )
    .unwrap();
    project_message_sent(
        &conn,
        "t",
        &delta_payload("m", " more", "s2", "u2", None),
        6,
    )
    .unwrap();

    let (text, streaming, sequence, text_sequence, text_json) = message_row(&conn, "m");
    assert_eq!(text, "");
    assert_eq!(streaming, 1);
    assert_eq!(sequence, Some(5));
    assert_eq!(text_sequence, 6);
    assert_eq!(text_json, None);
    let chunks = chunk_rows(&conn, "m");
    assert_eq!(chunks.len(), 3);
    assert_eq!(chunks[0].0, -1);
    assert_eq!(chunks[0].1, None);
    assert_eq!(decode_json_string(&chunks[0].2), Some("legacy ".into()));
    assert_eq!(chunks[1].0, 5);
    assert_eq!(chunks[2].0, 6);
    assert_eq!(
        load_message_text(&conn, "t", "m"),
        Some("legacy continued more".into())
    );
}

#[test]
fn completion_recovers_text_from_chunks_when_row_is_missing() {
    let conn = chunk_fixture();
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    project_message_sent(
        &conn,
        "t",
        &delta_payload("m", "Hello world", "s1", "u1", None),
        1,
    )
    .unwrap();
    conn.execute(
        "DELETE FROM projection_thread_messages WHERE thread_id = 't' AND message_id = 'm'",
        [],
    )
    .unwrap();
    assert_eq!(chunk_rows(&conn, "m").len(), 1);
    project_message_sent(&conn, "t", &complete_payload("m", "", "s2", "u2"), 2).unwrap();
    let (text, streaming, _, text_sequence, _) = message_row(&conn, "m");
    assert_eq!(text, "Hello world");
    assert_eq!(streaming, 0);
    assert_eq!(text_sequence, 2);
    assert!(chunk_rows(&conn, "m").is_empty());
}

fn insert_streaming_event(
    conn: &Connection,
    event_id: &str,
    stream_version: i64,
    occurred_at: &str,
    command_id: &str,
    payload: &Value,
) -> i64 {
    conn.execute(
        "INSERT INTO orchestration_events \
         (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, \
          command_id, causation_event_id, correlation_id, actor_kind, payload_json, metadata_json) \
         VALUES (?1, 'thread', 't', ?2, 'thread.message-sent', ?3, ?4, NULL, ?4, 'provider', ?5, ?6)",
        params![
            event_id,
            stream_version,
            occurred_at,
            command_id,
            payload.to_string(),
            persisted_metadata_json(None),
        ],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn insert_running_turn_fixture(conn: &Connection) {
    conn.execute(
        "INSERT INTO projection_turns \
         (thread_id, turn_id, state, requested_at, checkpoint_files_json) \
         VALUES ('t', 'turn-1', 'running', '2026-01-01T00:00:00.000Z', '[]')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projection_thread_sessions \
         (thread_id, status, provider_name, active_turn_id, updated_at, runtime_mode) \
         VALUES ('t', 'running', 'codex', 'turn-1', '2026-01-01T00:00:00.000Z', 'full-access')",
        [],
    )
    .unwrap();
}

#[test]
fn orphaned_streaming_message_emits_completion_event_and_replays() {
    let conn = chunk_fixture();
    insert_running_turn_fixture(&conn);
    let mut first = delta_payload("m", "partial ", "s1", "u1", None);
    first["turnId"] = json!("turn-1");
    let mut second = delta_payload("m", "answer", "s2", "u2", None);
    second["turnId"] = json!("turn-1");
    let first_seq = insert_streaming_event(&conn, "evt-1", 1, "s1", "live-1", &first);
    project_message_sent(&conn, "t", &first, first_seq).unwrap();
    let second_seq = insert_streaming_event(&conn, "evt-2", 2, "s2", "live-2", &second);
    project_message_sent(&conn, "t", &second, second_seq).unwrap();

    let now = "2026-02-01T00:00:00.000Z";
    let threads = recover_orphaned_turns_at(&conn, now);
    assert_eq!(threads, vec!["t".to_string()]);

    let completion_command = format!("restart-reconcile-message:t:m:{now}");
    let (
        sequence,
        stream_version,
        correlation_id,
        causation_id,
        actor_kind,
        occurred_at,
        payload_json,
        metadata_json,
    ): (
        i64,
        i64,
        String,
        Option<String>,
        String,
        String,
        String,
        String,
    ) = conn
        .query_row(
            "SELECT sequence, stream_version, correlation_id, causation_event_id, actor_kind, \
                    occurred_at, payload_json, metadata_json \
             FROM orchestration_events WHERE command_id = ?1",
            params![completion_command],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(sequence, second_seq + 1);
    assert_eq!(stream_version, 3);
    assert_eq!(correlation_id, completion_command);
    assert_eq!(causation_id, None);
    assert_eq!(actor_kind, "client");
    assert_eq!(occurred_at, now);
    let payload: Value = serde_json::from_str(&payload_json).unwrap();
    assert_eq!(payload["threadId"], json!("t"));
    assert_eq!(payload["messageId"], json!("m"));
    assert_eq!(payload["role"], json!("assistant"));
    assert_eq!(payload["text"], json!("partial answer"));
    assert_eq!(payload["turnId"], json!("turn-1"));
    assert_eq!(payload["streaming"], json!(false));
    assert_eq!(payload["createdAt"], json!(now));
    assert_eq!(payload["updatedAt"], json!(now));
    let metadata: Value = serde_json::from_str(&metadata_json).unwrap();
    assert_eq!(
        metadata.get(PERSISTED_EVENT_SCHEMA_VERSION_KEY),
        Some(&json!(CURRENT_PERSISTED_EVENT_SCHEMA_VERSION))
    );

    let (receipt_status, result_sequence, fingerprint_version, fingerprint): (
        String,
        i64,
        i64,
        String,
    ) = conn
        .query_row(
            "SELECT status, result_sequence, fingerprint_version, command_fingerprint \
             FROM orchestration_command_receipts WHERE command_id = ?1",
            params![completion_command],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(receipt_status, "accepted");
    assert_eq!(result_sequence, sequence);
    assert_eq!(
        fingerprint_version,
        ORCHESTRATION_COMMAND_FINGERPRINT_VERSION
    );
    assert_eq!(fingerprint.len(), 64);

    let session_sequence: i64 = conn
        .query_row(
            "SELECT sequence FROM orchestration_events \
             WHERE event_type = 'thread.session-set' ORDER BY sequence ASC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(sequence < session_sequence);

    let (text, streaming, _, text_sequence, text_json) = message_row(&conn, "m");
    assert_eq!(text, "partial answer");
    assert_eq!(streaming, 0);
    assert_eq!(text_sequence, sequence);
    assert_eq!(text_json, None);
    assert!(chunk_rows(&conn, "m").is_empty());
    assert!(segment_rows(&conn, "m").is_empty());

    // Replaying the stored journal reproduces the settled projection.
    conn.execute_batch(
        "DELETE FROM message_text_chunks WHERE thread_id = 't'; \
         DELETE FROM message_text_segments WHERE thread_id = 't'; \
         DELETE FROM projection_thread_messages WHERE thread_id = 't';",
    )
    .unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT event_type, stream_id, payload_json, sequence, occurred_at, metadata_json \
             FROM orchestration_events ORDER BY sequence",
        )
        .unwrap();
    let rows: Vec<(String, String, String, i64, String, String)> = stmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for (event_type, stream_id, payload_json, event_sequence, occurred_at, metadata_json) in rows {
        let parsed: Value = serde_json::from_str(&payload_json).unwrap();
        let payload = payload_after_persisted_upcast(&event_type, &parsed, &metadata_json);
        replay_projection_event(
            &conn,
            &event_type,
            &stream_id,
            &payload,
            event_sequence,
            &occurred_at,
        )
        .unwrap();
    }
    let (replayed_text, replayed_streaming, _, replayed_text_sequence, _) = message_row(&conn, "m");
    assert_eq!(replayed_text, "partial answer");
    assert_eq!(replayed_streaming, 0);
    assert_eq!(replayed_text_sequence, sequence);
    assert!(chunk_rows(&conn, "m").is_empty());

    // The completion event advances the text sequence fence, so a stale
    // delta can no longer reopen or overwrite the settled message.
    project_message_sent(&conn, "t", &first, first_seq).unwrap();
    let (fenced_text, fenced_streaming, _, fenced_sequence, _) = message_row(&conn, "m");
    assert_eq!(fenced_text, "partial answer");
    assert_eq!(fenced_streaming, 0);
    assert_eq!(fenced_sequence, sequence);
    assert!(chunk_rows(&conn, "m").is_empty());
}

#[test]
fn recovery_finalizes_streaming_message_behind_dangling_active_turn() {
    let conn = chunk_fixture();
    conn.execute(
        "INSERT INTO projection_thread_sessions \
         (thread_id, status, provider_name, active_turn_id, updated_at, runtime_mode) \
         VALUES ('t', 'stopped', 'codex', 'dangling-turn', '2026-01-01T00:00:00.000Z', 'full-access')",
        [],
    )
    .unwrap();
    let mut delta = delta_payload("m", "orphaned text", "s1", "u1", None);
    delta["turnId"] = json!("dangling-turn");
    let delta_seq = insert_streaming_event(&conn, "evt-1", 1, "s1", "live-1", &delta);
    project_message_sent(&conn, "t", &delta, delta_seq).unwrap();

    let now = "2026-03-01T00:00:00.000Z";
    let threads = recover_orphaned_turns_at(&conn, now);
    assert_eq!(threads, vec!["t".to_string()]);

    let completion_command = format!("restart-reconcile-message:t:m:{now}");
    let (sequence, stream_version): (i64, i64) = conn
        .query_row(
            "SELECT sequence, stream_version FROM orchestration_events WHERE command_id = ?1",
            params![completion_command],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(sequence, delta_seq + 1);
    assert_eq!(stream_version, 2);
    let session_sequence: i64 = conn
        .query_row(
            "SELECT sequence FROM orchestration_events \
             WHERE event_type = 'thread.session-set' ORDER BY sequence ASC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(sequence < session_sequence);

    let (text, streaming, _, text_sequence, _) = message_row(&conn, "m");
    assert_eq!(text, "orphaned text");
    assert_eq!(streaming, 0);
    assert_eq!(text_sequence, sequence);
    assert!(chunk_rows(&conn, "m").is_empty());
}

#[test]
fn replay_projection_persists_chunks_segments_and_settlement() {
    let conn = chunk_fixture();
    let first = delta_payload("m", "first", "s1", "u1", Some((101, "seg1")));
    let second = delta_payload("m", " second", "s2", "u2", Some((303, "seg2")));
    replay_projection_event(&conn, "thread.message-sent", "t", &first, 1, "s1").unwrap();
    replay_projection_event(&conn, "thread.message-sent", "t", &second, 2, "s2").unwrap();
    assert_eq!(chunk_rows(&conn, "m").len(), 2);
    assert_eq!(segment_rows(&conn, "m").len(), 2);
    assert_eq!(message_row(&conn, "m").3, 2);

    let complete = complete_payload("m", "first second", "s3", "u3");
    replay_projection_event(&conn, "thread.message-sent", "t", &complete, 3, "s3").unwrap();
    let (text, streaming, _, text_sequence, _) = message_row(&conn, "m");
    assert_eq!(text, "first second");
    assert_eq!(streaming, 0);
    assert_eq!(text_sequence, 3);
    assert!(chunk_rows(&conn, "m").is_empty());
    assert_eq!(segment_rows(&conn, "m").len(), 2);

    // Replay is idempotent for already-applied message events.
    replay_projection_event(&conn, "thread.message-sent", "t", &first, 1, "s1").unwrap();
    replay_projection_event(&conn, "thread.message-sent", "t", &complete, 3, "s3").unwrap();
    assert_eq!(message_row(&conn, "m").0, "first second");
    assert!(chunk_rows(&conn, "m").is_empty());
}

#[test]
fn rollback_removes_pruned_chunks_and_rejects_replayed_deltas() {
    let conn = chunk_fixture();
    let user = json!({
        "threadId": "t",
        "messageId": "m-user",
        "role": "user",
        "text": "remove this turn",
        "streaming": false,
        "source": "native",
        "createdAt": "2026-01-01T00:00:10.000Z",
        "updatedAt": "2026-01-01T00:00:10.000Z",
    });
    project_message_sent(&conn, "t", &user, 1).unwrap();
    let kept = delta_payload(
        "m-keep",
        "keep",
        "2026-01-01T00:00:01.000Z",
        "2026-01-01T00:00:01.000Z",
        None,
    );
    project_message_sent(&conn, "t", &kept, 2).unwrap();
    let pruned = delta_payload(
        "m-prune",
        "drop",
        "2026-01-01T00:00:20.000Z",
        "2026-01-01T00:00:20.000Z",
        None,
    );
    project_message_sent(&conn, "t", &pruned, 3).unwrap();

    apply_conversation_rollback_projection(
        &conn,
        "t",
        "m-user",
        &[],
        50,
        "2026-02-01T00:00:00.000Z",
        false,
    )
    .unwrap();
    let pruned_exists: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM projection_thread_messages WHERE thread_id = 't' AND message_id = 'm-prune'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pruned_exists, 0);
    assert!(chunk_rows(&conn, "m-prune").is_empty());
    assert!(segment_rows(&conn, "m-prune").is_empty());
    assert_eq!(chunk_rows(&conn, "m-keep").len(), 1);
    assert_eq!(message_row(&conn, "m-keep").3, 50);

    // Re-projecting an older delta after rollback must be ignored.
    project_message_sent(&conn, "t", &kept, 2).unwrap();
    assert_eq!(chunk_rows(&conn, "m-keep").len(), 1);
    assert_eq!(load_message_text(&conn, "t", "m-keep"), Some("keep".into()));
}
