use super::{
    Connection, HashMap, Map, OptionalExtension, Value, WsErr, commit_events, err, json,
    json_to_sql, normalize_command_attachments, open_state_rw, out_event, params,
    reject_attachment_invariant_with_receipt, require_command_id, require_thread, s, uuid_v4,
    validate_attachment_claim_available,
};

// ---- thread.messages.import / message.* ----

pub(super) fn decode_json_string(raw: &str) -> Option<String> {
    serde_json::from_str::<String>(raw).ok()
}

/// Mirror upstream `encodeMessageTextFallback` for the NUL hazard that SQLite
/// text readers truncate on; Rust strings cannot carry lone UTF-16 surrogates.
fn encode_message_text_fallback(text: &str) -> Option<String> {
    if text.contains('\0') {
        serde_json::to_string(text).ok()
    } else {
        None
    }
}

fn optional_json_text_param(p: &Value, key: &str) -> rusqlite::types::Value {
    match p.get(key) {
        None | Some(Value::Null) => rusqlite::types::Value::Null,
        Some(Value::String(value)) => rusqlite::types::Value::Text(value.clone()),
        Some(other) => rusqlite::types::Value::Text(other.to_string()),
    }
}

/// Resolve a stored message body the same way upstream's message repository
/// does: `text_json` wins over `text`, and streaming rows append their ordered
/// delta chunks. Returns `None` when no message row exists.
pub(super) fn load_message_text(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
) -> Option<String> {
    let row: Option<(Option<String>, Option<String>, i64)> = conn
        .query_row(
            "SELECT text, text_json, is_streaming FROM projection_thread_messages \
             WHERE thread_id = ?1 AND message_id = ?2",
            params![thread_id, message_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .ok()?;
    let (text_col, encoded, streaming) = row?;
    let mut out = encoded
        .as_deref()
        .and_then(decode_json_string)
        .unwrap_or_else(|| text_col.unwrap_or_default());
    if streaming == 1
        && let Ok(mut stmt) = conn.prepare(
            "SELECT text_json FROM message_text_chunks \
             WHERE thread_id = ?1 AND message_id = ?2 ORDER BY event_sequence",
        )
        && let Ok(mut rows) = stmt.query(params![thread_id, message_id])
    {
        while let Ok(Some(row)) = rows.next() {
            if let Ok(raw) = row.get::<_, String>(0) {
                out.push_str(&decode_json_string(&raw).unwrap_or(raw));
            }
        }
    }
    Some(out)
}

fn load_message_chunks_joined(conn: &Connection, thread_id: &str, message_id: &str) -> String {
    let mut out = String::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT text_json FROM message_text_chunks \
         WHERE thread_id = ?1 AND message_id = ?2 ORDER BY event_sequence",
    ) && let Ok(mut rows) = stmt.query(params![thread_id, message_id])
    {
        while let Ok(Some(row)) = rows.next() {
            if let Ok(raw) = row.get::<_, String>(0) {
                out.push_str(&decode_json_string(&raw).unwrap_or(raw));
            }
        }
    }
    out
}

fn load_existing_message_text(conn: &Connection, thread_id: &str, message_id: &str) -> String {
    load_message_text(conn, thread_id, message_id)
        .unwrap_or_else(|| load_message_chunks_joined(conn, thread_id, message_id))
}

struct ExistingTextSegment {
    sequence: i64,
    ended_at: String,
    text: String,
}

/// Segments joined with their ordered chunks, matching upstream's repository
/// read used when settling a multi-segment assistant message.
fn load_message_segments_for_message(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
) -> Vec<ExistingTextSegment> {
    let mut segment_chunks: HashMap<i64, Vec<String>> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT segment_sequence, text_json FROM message_text_chunks \
         WHERE thread_id = ?1 AND message_id = ?2 AND segment_sequence IS NOT NULL \
         ORDER BY event_sequence",
    ) && let Ok(mut rows) = stmt.query(params![thread_id, message_id])
    {
        while let Ok(Some(row)) = rows.next() {
            if let (Ok(Some(sequence)), Ok(raw)) =
                (row.get::<_, Option<i64>>(0), row.get::<_, String>(1))
            {
                segment_chunks
                    .entry(sequence)
                    .or_default()
                    .push(decode_json_string(&raw).unwrap_or(raw));
            }
        }
    }
    let mut segments = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT s.sequence, \
           COALESCE((SELECT c.updated_at FROM message_text_chunks AS c \
             WHERE c.thread_id = s.thread_id AND c.message_id = s.message_id \
               AND c.segment_sequence = s.sequence \
             ORDER BY c.event_sequence DESC LIMIT 1), s.ended_at), \
           s.text, s.text_json \
         FROM message_text_segments AS s \
         WHERE s.thread_id = ?1 AND s.message_id = ?2 \
         ORDER BY s.sequence ASC",
    ) && let Ok(mut rows) = stmt.query(params![thread_id, message_id])
    {
        while let Ok(Some(row)) = rows.next() {
            let Ok(sequence) = row.get::<_, i64>(0) else {
                continue;
            };
            let ended_at = row
                .get::<_, Option<String>>(1)
                .ok()
                .flatten()
                .unwrap_or_default();
            let text_col = row
                .get::<_, Option<String>>(2)
                .ok()
                .flatten()
                .unwrap_or_default();
            let encoded = row.get::<_, Option<String>>(3).ok().flatten();
            let mut text = encoded
                .as_deref()
                .and_then(decode_json_string)
                .unwrap_or(text_col);
            if let Some(chunks) = segment_chunks.get(&sequence) {
                for chunk in chunks {
                    text.push_str(chunk);
                }
            }
            segments.push(ExistingTextSegment {
                sequence,
                ended_at,
                text,
            });
        }
    }
    segments
}

pub(super) fn persisted_event_sequence(conn: &Connection, event_id: &str) -> Result<i64, WsErr> {
    conn.query_row(
        "SELECT sequence FROM orchestration_events WHERE event_id = ?1",
        params![event_id],
        |r| r.get(0),
    )
    .map_err(|e| err(format!("resolve persisted event sequence: {e}")))
}

fn consolidate_message_segments(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
    resolved_text: &str,
    last_updated_at: &str,
) -> Result<(), WsErr> {
    let segments = load_message_segments_for_message(conn, thread_id, message_id);
    if segments.len() > 1 {
        let joined: String = segments
            .iter()
            .map(|segment| segment.text.as_str())
            .collect();
        if joined == resolved_text {
            let last_index = segments.len() - 1;
            for (index, segment) in segments.iter().enumerate() {
                let ended_at = if index == last_index {
                    last_updated_at
                } else {
                    segment.ended_at.as_str()
                };
                let segment_text_json = encode_message_text_fallback(&segment.text);
                conn.execute(
                    "UPDATE message_text_segments SET text = ?1, text_json = ?2, ended_at = ?3 \
                     WHERE thread_id = ?4 AND message_id = ?5 AND sequence = ?6",
                    params![
                        segment.text,
                        segment_text_json,
                        ended_at,
                        thread_id,
                        message_id,
                        segment.sequence
                    ],
                )
                .map_err(|e| err(format!("materialize message segment: {e}")))?;
            }
            return Ok(());
        }
    }
    conn.execute(
        "DELETE FROM message_text_segments WHERE thread_id = ?1 AND message_id = ?2",
        params![thread_id, message_id],
    )
    .map_err(|e| err(format!("delete message segments: {e}")))?;
    Ok(())
}

fn plan_orphan_streaming_completion_commands(
    conn: &Connection,
    thread_id: &str,
    now: &str,
) -> Result<Vec<Map<String, Value>>, WsErr> {
    let mut stmt = conn
        .prepare(
            "SELECT message_id, turn_id FROM projection_thread_messages \
             WHERE thread_id = ?1 AND role = 'assistant' AND is_streaming = 1 \
             ORDER BY COALESCE(sequence, 0) ASC, created_at ASC, message_id ASC",
        )
        .map_err(|e| err(format!("orphaned streaming messages: {e}")))?;
    let rows = stmt
        .query_map(params![thread_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })
        .map_err(|e| err(format!("orphaned streaming messages: {e}")))?;
    let mut commands = Vec::new();
    for row in rows {
        let (message_id, turn_id) =
            row.map_err(|e| err(format!("orphaned streaming messages: {e}")))?;
        let mut command = Map::new();
        command.insert("type".into(), json!("thread.message.assistant.complete"));
        command.insert(
            "commandId".into(),
            json!(format!(
                "restart-reconcile-message:{thread_id}:{message_id}:{now}"
            )),
        );
        command.insert("threadId".into(), json!(thread_id));
        command.insert("messageId".into(), json!(message_id));
        if let Some(turn_id) = turn_id {
            command.insert("turnId".into(), json!(turn_id));
        }
        command.insert("createdAt".into(), json!(now));
        commands.push(command);
    }
    Ok(commands)
}

pub(super) fn settle_orphaned_streaming_messages(
    conn: &Connection,
    thread_id: &str,
    now: &str,
) -> Result<(), WsErr> {
    for command in plan_orphan_streaming_completion_commands(conn, thread_id, now)? {
        assistant_message_event_on(conn, &command, false)?;
    }
    Ok(())
}

fn append_message_text_chunk(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
    p: &Value,
    event_sequence: i64,
) -> Result<(), WsErr> {
    let state: Option<(i64, Option<String>, Option<i64>, String, String, i64)> = conn
        .query_row(
            "SELECT COALESCE(text_event_sequence, 0), turn_id, sequence, role, source, \
               CASE WHEN text <> '' OR text_json IS NOT NULL THEN 1 ELSE 0 END \
             FROM projection_thread_messages WHERE thread_id = ?1 AND message_id = ?2",
            params![thread_id, message_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()
        .map_err(|e| err(format!("message chunk state: {e}")))?;
    if let Some((text_event_sequence, _, _, _, _, _)) = &state
        && *text_event_sequence >= event_sequence
    {
        return Ok(());
    }
    let has_body = state.as_ref().map(|row| row.5 == 1).unwrap_or(false);
    let role = p.get("role").and_then(Value::as_str).unwrap_or("assistant");
    let source = p.get("source").and_then(Value::as_str).unwrap_or("native");
    let created_at = p.get("createdAt").cloned().unwrap_or(Value::Null);
    let updated_at = p.get("updatedAt").cloned().unwrap_or(Value::Null);
    let turn_id = p.get("turnId").cloned().unwrap_or(Value::Null);

    match &state {
        None => {
            conn.execute(
                "INSERT INTO projection_thread_messages \
                 (message_id, thread_id, turn_id, role, text, is_streaming, created_at, updated_at, \
                  attachments_json, source, skills_json, mentions_json, dispatch_mode, \
                  dispatch_origin, sequence, text_event_sequence) \
                 VALUES (?1, ?2, ?3, ?4, '', 1, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13)",
                params![
                    message_id,
                    thread_id,
                    json_to_sql(&turn_id),
                    role,
                    json_to_sql(&created_at),
                    json_to_sql(&updated_at),
                    optional_json_text_param(p, "attachments"),
                    source,
                    optional_json_text_param(p, "skills"),
                    optional_json_text_param(p, "mentions"),
                    optional_json_text_param(p, "dispatchMode"),
                    optional_json_text_param(p, "dispatchOrigin"),
                    event_sequence,
                ],
            )
            .map_err(|e| err(format!("message chunk insert: {e}")))?;
        }
        Some(_) => {
            if has_body {
                // A resumed/imported body leaves the hot row as a detached
                // prefix chunk so the full message keeps it exactly once.
                conn.execute(
                    "INSERT INTO message_text_chunks \
                     (thread_id, message_id, event_sequence, segment_sequence, text_json, updated_at) \
                     SELECT thread_id, message_id, -1, NULL, \
                       COALESCE(text_json, json_quote(text)), updated_at \
                     FROM projection_thread_messages \
                     WHERE thread_id = ?1 AND message_id = ?2 \
                     ON CONFLICT (thread_id, message_id, event_sequence) DO NOTHING",
                    params![thread_id, message_id],
                )
                .map_err(|e| err(format!("legacy message chunk move: {e}")))?;
            }
            conn.execute(
                "UPDATE projection_thread_messages SET \
                   updated_at = ?3, \
                   is_streaming = 1, \
                   text_event_sequence = ?4, \
                   text = CASE WHEN ?5 THEN '' ELSE text END, \
                   text_json = CASE WHEN ?5 THEN NULL ELSE text_json END, \
                   turn_id = COALESCE(turn_id, ?6), \
                   sequence = COALESCE(sequence, ?7), \
                   role = ?8, \
                   source = ?9, \
                   attachments_json = COALESCE(?10, attachments_json), \
                   skills_json = COALESCE(?11, skills_json), \
                   mentions_json = COALESCE(?12, mentions_json), \
                   dispatch_mode = COALESCE(?13, dispatch_mode), \
                   dispatch_origin = COALESCE(?14, dispatch_origin) \
                 WHERE thread_id = ?1 AND message_id = ?2",
                params![
                    thread_id,
                    message_id,
                    json_to_sql(&updated_at),
                    event_sequence,
                    if has_body { 1i64 } else { 0i64 },
                    json_to_sql(&turn_id),
                    event_sequence,
                    role,
                    source,
                    optional_json_text_param(p, "attachments"),
                    optional_json_text_param(p, "skills"),
                    optional_json_text_param(p, "mentions"),
                    optional_json_text_param(p, "dispatchMode"),
                    optional_json_text_param(p, "dispatchOrigin"),
                ],
            )
            .map_err(|e| err(format!("message chunk update: {e}")))?;
        }
    }

    let started_at = p
        .get("segmentStartedAt")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let max_segment: Option<i64> = conn
        .query_row(
            "SELECT MAX(sequence) FROM message_text_segments \
             WHERE thread_id = ?1 AND message_id = ?2",
            params![thread_id, message_id],
            |r| r.get::<_, Option<i64>>(0),
        )
        .map_err(|e| err(format!("message segment sequence: {e}")))?;
    let opens_segment = started_at.is_some() || max_segment.is_none();
    let segment_sequence = if opens_segment {
        p.get("segmentSequence")
            .and_then(Value::as_i64)
            .unwrap_or(event_sequence)
    } else {
        max_segment.unwrap_or(event_sequence)
    };
    if opens_segment {
        conn.execute(
            "UPDATE message_text_chunks SET segment_sequence = NULL \
             WHERE thread_id = ?1 AND message_id = ?2 AND segment_sequence = ?3",
            params![thread_id, message_id, segment_sequence],
        )
        .map_err(|e| err(format!("message segment detach: {e}")))?;
        let segment_started = started_at.unwrap_or_else(|| {
            p.get("createdAt")
                .and_then(Value::as_str)
                .unwrap_or_default()
        });
        let segment_ended = p
            .get("updatedAt")
            .and_then(Value::as_str)
            .unwrap_or_default();
        conn.execute(
            "INSERT INTO message_text_segments \
             (thread_id, message_id, sequence, started_at, ended_at, text) \
             VALUES (?1, ?2, ?3, ?4, ?5, '') \
             ON CONFLICT (thread_id, message_id, sequence) DO UPDATE SET \
               text = '', text_json = NULL, \
               started_at = excluded.started_at, ended_at = excluded.ended_at",
            params![
                thread_id,
                message_id,
                segment_sequence,
                segment_started,
                segment_ended
            ],
        )
        .map_err(|e| err(format!("message segment upsert: {e}")))?;
    }

    let chunk_text = p.get("text").and_then(Value::as_str).unwrap_or("");
    let text_json =
        serde_json::to_string(chunk_text).map_err(|e| err(format!("encode message chunk: {e}")))?;
    let chunk_updated_at = p
        .get("updatedAt")
        .and_then(Value::as_str)
        .unwrap_or_default();
    conn.execute(
        "INSERT INTO message_text_chunks \
         (thread_id, message_id, event_sequence, segment_sequence, text_json, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            thread_id,
            message_id,
            event_sequence,
            segment_sequence,
            text_json,
            chunk_updated_at
        ],
    )
    .map_err(|e| err(format!("message chunk append: {e}")))?;
    Ok(())
}

pub(super) fn project_message_sent(
    conn: &Connection,
    thread_id: &str,
    p: &Value,
    event_sequence: i64,
) -> Result<(), WsErr> {
    let g = |k: &str| p.get(k).cloned().unwrap_or(Value::Null);
    let message_id = p
        .get("messageId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let role = p.get("role").and_then(Value::as_str).unwrap_or("");
    let streaming = p.get("streaming").and_then(Value::as_bool).unwrap_or(false);
    let is_assistant = role == "assistant";

    if is_assistant && streaming {
        return append_message_text_chunk(conn, thread_id, &message_id, p, event_sequence);
    }
    if is_assistant {
        let applied: Option<i64> = conn
            .query_row(
                "SELECT text_event_sequence FROM projection_thread_messages \
                 WHERE thread_id = ?1 AND message_id = ?2",
                params![thread_id, message_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| err(format!("message text sequence: {e}")))?;
        if let Some(sequence) = applied
            && sequence >= event_sequence
        {
            return Ok(());
        }
    }

    let existing_meta: Option<(Option<String>, Option<i64>)> = conn
        .query_row(
            "SELECT turn_id, sequence FROM projection_thread_messages \
             WHERE thread_id = ?1 AND message_id = ?2",
            params![thread_id, message_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| err(format!("message projection state: {e}")))?;
    let existing_text = load_message_text(conn, thread_id, &message_id);
    let payload_text = p.get("text").and_then(Value::as_str).unwrap_or("");
    let resolved_text = if streaming {
        format!("{}{}", existing_text.unwrap_or_default(), payload_text)
    } else if payload_text.is_empty() {
        existing_text.unwrap_or_else(|| load_message_chunks_joined(conn, thread_id, &message_id))
    } else {
        payload_text.to_string()
    };
    let turn_id = match existing_meta
        .as_ref()
        .and_then(|(turn_id, _)| turn_id.clone())
    {
        Some(turn_id) => json!(turn_id),
        None => g("turnId"),
    };
    let sequence = existing_meta
        .as_ref()
        .and_then(|(_, sequence)| *sequence)
        .unwrap_or(event_sequence);

    if is_assistant && !streaming {
        let last_updated_at = p
            .get("updatedAt")
            .and_then(Value::as_str)
            .unwrap_or_default();
        consolidate_message_segments(
            conn,
            thread_id,
            &message_id,
            &resolved_text,
            last_updated_at,
        )?;
    }

    let text_json = encode_message_text_fallback(&resolved_text);
    conn.execute(
        "INSERT INTO projection_thread_messages \
         (message_id, thread_id, turn_id, role, text, is_streaming, created_at, updated_at, \
          attachments_json, source, skills_json, mentions_json, dispatch_mode, dispatch_origin, \
          starts_new_turn, async_user_input_json, sequence, text_json) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18) \
         ON CONFLICT(thread_id, message_id) DO UPDATE SET \
          turn_id = excluded.turn_id, \
          role = excluded.role, \
          text = excluded.text, \
          text_json = excluded.text_json, \
          is_streaming = excluded.is_streaming, \
          source = excluded.source, \
          sequence = COALESCE(projection_thread_messages.sequence, excluded.sequence), \
          updated_at = excluded.updated_at, \
          attachments_json = COALESCE(excluded.attachments_json, projection_thread_messages.attachments_json), \
          skills_json = COALESCE(excluded.skills_json, projection_thread_messages.skills_json), \
          mentions_json = COALESCE(excluded.mentions_json, projection_thread_messages.mentions_json), \
          dispatch_mode = COALESCE(excluded.dispatch_mode, projection_thread_messages.dispatch_mode), \
          dispatch_origin = COALESCE(excluded.dispatch_origin, projection_thread_messages.dispatch_origin), \
          starts_new_turn = COALESCE(excluded.starts_new_turn, projection_thread_messages.starts_new_turn), \
          async_user_input_json = COALESCE(excluded.async_user_input_json, projection_thread_messages.async_user_input_json)",
        params![
            message_id,
            thread_id,
            json_to_sql(&turn_id),
            role,
            resolved_text,
            if streaming { 1 } else { 0 },
            json_to_sql(&g("createdAt")),
            json_to_sql(&g("updatedAt")),
            optional_json_text_param(p, "attachments"),
            g("source").as_str().unwrap_or("native").to_string(),
            optional_json_text_param(p, "skills"),
            optional_json_text_param(p, "mentions"),
            optional_json_text_param(p, "dispatchMode"),
            optional_json_text_param(p, "dispatchOrigin"),
            optional_json_text_param(p, "startsNewTurn"),
            optional_json_text_param(p, "asyncUserInput"),
            sequence,
            text_json,
        ],
    )
    .map_err(|e| err(format!("message projection: {e}")))?;

    if is_assistant {
        conn.execute(
            "DELETE FROM message_text_chunks WHERE thread_id = ?1 AND message_id = ?2",
            params![thread_id, message_id],
        )
        .map_err(|e| err(format!("settle message chunks: {e}")))?;
        conn.execute(
            "UPDATE projection_thread_messages SET text_event_sequence = ?3 \
             WHERE thread_id = ?1 AND message_id = ?2",
            params![thread_id, message_id, event_sequence],
        )
        .map_err(|e| err(format!("settle message text sequence: {e}")))?;
    }
    Ok(())
}

pub(super) fn messages_import(command: &Map<String, Value>) -> Result<Value, WsErr> {
    let mut conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| err(e.to_string()))?;
    if let Err(error) = super::claim_attachments_for_accepted_command(&tx, command) {
        drop(tx);
        if error.0.starts_with("Managed attachment claim was rejected:") {
            super::insert_invariant_rejected_receipt(&conn, command, &error.0);
        }
        return Err(error);
    }
    let result = import_in_transaction(&tx, command)?;
    tx.commit().map_err(|e| err(e.to_string()))?;
    crate::orchestration_reads::notify_domain_event();
    Ok(result)
}

pub(super) fn import_in_transaction(
    conn: &rusqlite::Transaction<'_>,
    command: &Map<String, Value>,
) -> Result<Value, WsErr> {
    require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let created_at = s(command, "createdAt").ok_or_else(|| err("missing createdAt"))?;
    let messages = command
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    require_thread(conn, &thread_id)?;
    if messages.is_empty() {
        return Err(err("Command produced no events."));
    }
    let mut events = Vec::new();
    for m in &messages {
        let mut payload = Map::new();
        payload.insert("threadId".into(), json!(thread_id));
        payload.insert(
            "messageId".into(),
            m.get("messageId").cloned().unwrap_or(Value::Null),
        );
        payload.insert("role".into(), m.get("role").cloned().unwrap_or(Value::Null));
        payload.insert("text".into(), m.get("text").cloned().unwrap_or(Value::Null));
        if let Some(v) = m.get("attachments") {
            payload.insert("attachments".into(), v.clone());
        }
        if let Some(v) = m.get("dispatchOrigin") {
            payload.insert("dispatchOrigin".into(), v.clone());
        }
        payload.insert("turnId".into(), Value::Null);
        payload.insert("streaming".into(), json!(false));
        payload.insert(
            "source".into(),
            m.get("source").cloned().unwrap_or(json!("native")),
        );
        payload.insert(
            "createdAt".into(),
            m.get("createdAt").cloned().unwrap_or(Value::Null),
        );
        payload.insert(
            "updatedAt".into(),
            m.get("updatedAt").cloned().unwrap_or(Value::Null),
        );
        events.push(out_event(
            "thread.message-sent",
            &thread_id,
            &created_at,
            Value::Object(payload),
        ));
    }
    let seq = super::append_events(conn, &events, command)?;
    for ev in &events {
        let event_sequence = persisted_event_sequence(conn, &ev.event_id)?;
        project_message_sent(conn, &thread_id, &ev.payload, event_sequence)?;
    }
    Ok(json!({ "sequence": seq }))
}

pub(super) fn assistant_message_event(
    command: &Map<String, Value>,
    delta: bool,
) -> Result<Value, WsErr> {
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    assistant_message_event_on(&conn, command, delta)
}

fn assistant_message_event_on(
    conn: &Connection,
    command: &Map<String, Value>,
    delta: bool,
) -> Result<Value, WsErr> {
    require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let created_at = s(command, "createdAt").ok_or_else(|| err("missing createdAt"))?;
    let message_id = s(command, "messageId").ok_or_else(|| err("missing messageId"))?;
    require_thread(conn, &thread_id)?;
    let normalized_attachments = match normalize_command_attachments(conn, command, &thread_id) {
        Ok(value) => value,
        Err(error) => {
            return Err(reject_attachment_invariant_with_receipt(
                conn, command, error,
            ));
        }
    };
    if let Err(error) = validate_attachment_claim_available(conn, command) {
        return Err(reject_attachment_invariant_with_receipt(
            conn, command, error,
        ));
    }
    let existing: Option<(String, i64, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT role, is_streaming, turn_id, async_user_input_json \
             FROM projection_thread_messages WHERE thread_id = ?1 AND message_id = ?2",
            params![thread_id, message_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok();
    if delta
        && command.get("attachments").is_some()
        && existing
            .as_ref()
            .map(|(role, streaming, _, _)| role != "assistant" || *streaming == 1)
            .unwrap_or(true)
    {
        return Err(err(
            "Late image snapshots require an already finalized assistant message.",
        ));
    }
    let existing_turn = existing.as_ref().and_then(|(_, _, t, _)| t.clone());
    let turn_id = existing_turn
        .or_else(|| s(command, "turnId"))
        .map_or(Value::Null, |v| json!(v));
    let existing_full_text = load_existing_message_text(conn, &thread_id, &message_id);
    let delta_text = command.get("delta").and_then(Value::as_str).unwrap_or("");
    let mut payload = Map::new();
    payload.insert("threadId".into(), json!(thread_id));
    payload.insert("messageId".into(), json!(message_id));
    payload.insert("role".into(), json!("assistant"));
    if delta {
        payload.insert(
            "text".into(),
            command.get("delta").cloned().unwrap_or(json!("")),
        );
    } else {
        payload.insert("text".into(), json!(existing_full_text));
        if let Some(v) = command.get("asyncQuestions") {
            let aui = existing
                .as_ref()
                .and_then(|(_, _, _, a)| a.clone())
                .and_then(|j| serde_json::from_str::<Value>(&j).ok())
                .unwrap_or_else(|| json!({"questions": v.clone()}));
            payload.insert("asyncUserInput".into(), aui);
        }
    }
    if let Some(v) = normalized_attachments.as_ref() {
        payload.insert("attachments".into(), v.clone());
    }
    if delta {
        for k in ["segmentStartedAt", "segmentSequence"] {
            if let Some(v) = command.get(k) {
                payload.insert(k.to_string(), v.clone());
            }
        }
    }
    payload.insert("turnId".into(), turn_id);
    payload.insert("streaming".into(), json!(delta));
    payload.insert("createdAt".into(), json!(created_at));
    payload.insert("updatedAt".into(), json!(created_at));
    let first = out_event(
        "thread.message-sent",
        &thread_id,
        &created_at,
        Value::Object(payload),
    );
    let mut events = vec![first.clone_shallow()];
    let finalized_before = existing
        .as_ref()
        .map(|(role, streaming, _, _)| role == "assistant" && *streaming != 1)
        .unwrap_or(false);
    if delta && finalized_before {
        // Late delta on a settled message: re-settle in the same command.
        let mut settle = first.clone_shallow();
        settle.event_id = uuid_v4();
        settle.payload["streaming"] = json!(false);
        settle.payload["text"] = json!(format!("{existing_full_text}{delta_text}"));
        events.push(settle);
    }
    let seq = commit_events(conn, &events, command)?;
    for ev in &events {
        let event_sequence = persisted_event_sequence(conn, &ev.event_id)?;
        project_message_sent(conn, &thread_id, &ev.payload, event_sequence)?;
    }
    Ok(json!({ "sequence": seq }))
}
