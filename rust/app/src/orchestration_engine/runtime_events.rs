use super::{
    Connection, Map, OptionalExtension, Value, WsErr, err, iso_now_ms, json, open_state_rw, params,
    uuid_v4,
};

/// Durable provider-runtime event feed, lean port of upstream ingestion's
/// persistence half: every significant raw provider event lands in
/// `provider_runtime_events` so diagnose/read tools have real forensics.
/// Retention is per-thread: past the cap the oldest rows are dropped in the
/// same write, so a runaway turn cannot grow the table without bound.
const RUNTIME_EVENTS_RETENTION_PER_THREAD: i64 = 5_000;
const RUNTIME_EVENTS_PRUNE_INTERVAL: u64 = 64;
const PROVIDER_RUNTIME_INGRESS_EVENT_MAX_BYTES: usize = 512 * 1024;
const PROVIDER_RUNTIME_EVENT_MAX_BYTES: usize = 2 * 1024 * 1024;
const JOURNAL_STRING_LEAF_BUDGET_BYTES: usize = 64 * 1024;

fn truncate_utf8_to_bytes(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

fn shrink_runtime_event_strings(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(truncate_utf8_to_bytes(
            text,
            JOURNAL_STRING_LEAF_BUDGET_BYTES,
        )),
        Value::Array(items) => {
            Value::Array(items.iter().map(shrink_runtime_event_strings).collect())
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, leaf)| (key.clone(), shrink_runtime_event_strings(leaf)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn raw_event_marker(raw: &Value, reason: &str, original_bytes: usize) -> Value {
    let mut compacted_raw = Map::new();
    if let Some(source) = raw.get("source").and_then(Value::as_str) {
        compacted_raw.insert("source".to_string(), json!(source));
    }
    for key in ["method", "messageType"] {
        if let Some(value) = raw.get(key).and_then(Value::as_str) {
            compacted_raw.insert(key.to_string(), json!(value));
        }
    }
    compacted_raw.insert(
        "payload".to_string(),
        json!({
            "synaraTruncated": true,
            "reason": reason,
            "originalBytes": original_bytes,
        }),
    );
    Value::Object(compacted_raw)
}

fn compact_provider_runtime_event_for_ingress(mut event: Value) -> Value {
    let original_bytes = event.to_string().len();
    if original_bytes <= PROVIDER_RUNTIME_INGRESS_EVENT_MAX_BYTES {
        return event;
    }
    let raw = event.get("raw").cloned();
    let Some(raw) = raw else {
        return event;
    };
    let Some(object) = event.as_object_mut() else {
        return event;
    };
    object.insert(
        "raw".to_string(),
        raw_event_marker(
            &raw,
            "provider runtime event exceeded the callback ingress size limit",
            original_bytes,
        ),
    );
    event
}

fn encode_persistable_provider_runtime_event(mut event: Value) -> Result<String, WsErr> {
    let encoded = event.to_string();
    if encoded.len() <= PROVIDER_RUNTIME_EVENT_MAX_BYTES {
        return Ok(encoded);
    }
    let original_bytes = encoded.len();
    let raw = event.get("raw").cloned();
    let payload = event.get("payload").cloned();
    let Some(object) = event.as_object_mut() else {
        return Err(err(
            "Provider runtime event exceeds the durable journal size limit.",
        ));
    };
    if let Some(payload) = payload {
        object.insert(
            "payload".to_string(),
            shrink_runtime_event_strings(&payload),
        );
    }
    if let Some(raw) = raw {
        object.insert(
            "raw".to_string(),
            raw_event_marker(
                &raw,
                "provider runtime event exceeded the durable journal size limit",
                original_bytes,
            ),
        );
    }
    let compacted = event.to_string();
    if compacted.len() <= PROVIDER_RUNTIME_EVENT_MAX_BYTES {
        Ok(compacted)
    } else {
        Err(err(format!(
            "Provider runtime event exceeds {PROVIDER_RUNTIME_EVENT_MAX_BYTES} bytes after payload truncation and raw compaction."
        )))
    }
}

/// Per-thread retention sweep over the durable runtime journal.
///
/// Upstream releases journal history through consumer cursors, keeping open
/// turns and checkpoint-relevant rows. The Rust slice keeps a flat per-thread
/// tail but must never delete a `turn.diff.updated` row that a live
/// `provider-diff:<eventId>` checkpoint placeholder still points at, because
/// that reference is how a running turn resolves its provider patch.
fn prune_provider_runtime_events(
    conn: &Connection,
    thread_id: &str,
) -> Result<usize, rusqlite::Error> {
    conn.execute(
        "DELETE FROM provider_runtime_events \
         WHERE thread_id = ?1 AND sequence < ( \
           SELECT MIN(sequence) FROM ( \
             SELECT sequence FROM provider_runtime_events \
             WHERE thread_id = ?1 ORDER BY sequence DESC LIMIT ?2)) \
           AND NOT EXISTS ( \
             SELECT 1 FROM projection_turns AS turn \
             WHERE turn.thread_id = provider_runtime_events.thread_id \
               AND turn.checkpoint_ref = \
                   'provider-diff:' || provider_runtime_events.event_id)",
        params![thread_id, RUNTIME_EVENTS_RETENTION_PER_THREAD],
    )
}

/// Single ordered durable append for provider runtime events.
///
/// Callers pass their own connection, so writes land on
/// `provider_runtime_events.sequence` in the exact order the provider
/// notifications were handled. That is the ordering guarantee the async
/// forensics writer cannot give: its background thread may flush later than a
/// synchronous neighbour. The row contract matches upstream
/// `ProviderRuntimeEventRepository.append`: ingress compaction, size
/// compaction, idempotent insert by `event_id`, conflict detection for a
/// reused id, and a bounded retention sweep afterwards.
///
/// Returns the stored `sequence`; a duplicate id returns the sequence of the
/// original row (SQLite may have burned an AUTOINCREMENT value on the ignored
/// insert, so sequence gaps are valid).
pub(crate) fn append_provider_runtime_event_ordered(
    conn: &Connection,
    event_id: &str,
    thread_id: &str,
    turn_id: Option<&str>,
    event_type: &str,
    event: Value,
) -> Result<i64, WsErr> {
    let ingress_compacted = compact_provider_runtime_event_for_ingress(event);
    let serialized = encode_persistable_provider_runtime_event(ingress_compacted)?;
    let inserted = conn
        .execute(
            "INSERT OR IGNORE INTO provider_runtime_events \
             (event_id, thread_id, turn_id, event_type, event_json, persisted_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                event_id,
                thread_id,
                turn_id,
                event_type,
                serialized,
                iso_now_ms(),
            ],
        )
        .map_err(|e| err(format!("provider runtime event: {e}")))?;
    let sequence = if inserted == 0 {
        let existing: Option<(i64, String)> = conn
            .query_row(
                "SELECT sequence, event_json FROM provider_runtime_events WHERE event_id = ?1",
                params![event_id],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|e| err(format!("provider runtime event conflict: {e}")))?;
        let Some((sequence, existing_json)) = existing else {
            // INSERT OR IGNORE also swallows CHECK violations; an ignored row
            // that cannot be found is a persistence failure, not a no-op.
            return Err(err(
                "Provider runtime event was not persisted and no stored row matches its id.",
            ));
        };
        if existing_json != serialized {
            return Err(err(format!(
                "Provider event '{event_id}' was reused with different content."
            )));
        }
        sequence
    } else {
        conn.query_row(
            "SELECT sequence FROM provider_runtime_events WHERE event_id = ?1",
            params![event_id],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|e| err(format!("provider runtime event sequence: {e}")))?
    };
    if sequence % RUNTIME_EVENTS_PRUNE_INTERVAL as i64 == 0 {
        let _ = prune_provider_runtime_events(conn, thread_id);
    }
    Ok(sequence)
}

struct RuntimeEventWrite {
    state_dir: String,
    thread_id: String,
    turn_id: Option<String>,
    event_type: String,
    serialized: String,
    event_id: String,
    persisted_at: String,
}

fn runtime_event_sender() -> &'static std::sync::mpsc::SyncSender<RuntimeEventWrite> {
    static TX: std::sync::OnceLock<std::sync::mpsc::SyncSender<RuntimeEventWrite>> =
        std::sync::OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<RuntimeEventWrite>(2048);
        let _ = std::thread::Builder::new()
            .name("synara-forensics".into())
            .spawn(move || {
                let mut cached_dir = String::new();
                let mut cached_conn: Option<rusqlite::Connection> = None;
                let mut writes_since_prune: u64 = 0;
                while let Ok(item) = rx.recv() {
                    if cached_conn.is_none() || cached_dir != item.state_dir {
                        cached_conn = open_state_rw().ok();
                        if let Some(ref c) = cached_conn {
                            let _ = c.execute_batch("PRAGMA busy_timeout = 5000;");
                        }
                        cached_dir = item.state_dir.clone();
                    }
                    let Some(ref conn) = cached_conn else {
                        continue;
                    };
                    let _ = conn.execute(
                        "INSERT OR IGNORE INTO provider_runtime_events \
                         (event_id, thread_id, turn_id, event_type, event_json, persisted_at) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        rusqlite::params![
                            item.event_id,
                            item.thread_id,
                            item.turn_id,
                            item.event_type,
                            item.serialized,
                            item.persisted_at,
                        ],
                    );
                    writes_since_prune = writes_since_prune.wrapping_add(1);
                    if writes_since_prune % RUNTIME_EVENTS_PRUNE_INTERVAL == 0 {
                        let _ = prune_provider_runtime_events(conn, &item.thread_id);
                    }
                }
            });
        tx
    })
}

pub fn persist_runtime_event(
    thread_id: &str,
    turn_id: Option<&str>,
    event_type: &str,
    event: &Value,
) {
    let serialized = event.to_string();
    if serialized.len() > 2 * 1024 * 1024 {
        return;
    }
    let item = RuntimeEventWrite {
        state_dir: crate::todo::state_dir(),
        thread_id: thread_id.to_string(),
        turn_id: turn_id.map(str::to_string),
        event_type: event_type.to_string(),
        serialized,
        event_id: uuid_v4(),
        persisted_at: iso_now_ms(),
    };
    let _ = runtime_event_sender().try_send(item);
}
