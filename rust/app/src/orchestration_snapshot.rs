//! `orchestration.getSnapshot` rebuilds the OrchestrationReadModel from the
//! live WAL database. Column names in the projection tables mirror the wire fields in
//! snake_case; `*_json` columns embed JSON sub-objects, INTEGER 0/1 columns
//! are booleans on the wire.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value, json};
use unicode_segmentation::UnicodeSegmentation;

use crate::todo::{WsErr, state_dir};

/// Maximum persisted messages hydrated per thread, matching the upstream
/// projection window (`MAX_THREAD_MESSAGES` in ProjectionSnapshotQuery).
const MAX_THREAD_MESSAGES: usize = 2_000;

/// Upper bound, in UTF-16 code units and including the trailing ellipsis, of
/// `latestReplyPreview`.
const THREAD_LATEST_REPLY_PREVIEW_MAX_LENGTH: usize = 240;
/// Characters of a reply read to build its preview: three times the preview so
/// Markdown markup rarely leaves it short.
const THREAD_LATEST_REPLY_PREVIEW_SOURCE_LENGTH: usize =
    3 * THREAD_LATEST_REPLY_PREVIEW_MAX_LENGTH;
/// Six JSON characters per UTF-16 code unit, plus one lookahead unit and quotes.
const THREAD_LATEST_REPLY_PREVIEW_ENCODED_SOURCE_LENGTH: usize =
    6 * (THREAD_LATEST_REPLY_PREVIEW_SOURCE_LENGTH + 1) + 2;

fn err(msg: impl Into<String>) -> WsErr {
    WsErr(msg.into(), Some("ORCHESTRATION"))
}

/// Read-only handle onto the live WAL-mode `state.sqlite` database.
pub(crate) struct StateCopy {
    pub(crate) conn: Connection,
}

pub(crate) fn open_state_copy() -> Option<StateCopy> {
    let db = PathBuf::from(state_dir()).join("state.sqlite");
    let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    Some(StateCopy { conn })
}

/// Polling subscribers read the same database many times per second. Keep
/// SQLite's parsed schema between polls, but never hold a read transaction
/// across calls or hold the pool lock while running SQL.
pub(crate) fn with_state_reader<T>(read: impl FnOnce(&Connection) -> T) -> Option<T> {
    #[cfg(unix)]
    {
        static READERS: readers::Pool = readers::Pool::new();
        READERS.read(&PathBuf::from(state_dir()).join("state.sqlite"), read)
    }
    #[cfg(not(unix))]
    {
        // In particular, don't retain handles that block file replacement on Windows.
        Some(read(&open_state_copy()?.conn))
    }
}

#[cfg(unix)]
mod readers {
    use super::{Connection, OpenFlags};
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    struct Reader {
        path: PathBuf,
        device: u64,
        inode: u64,
        conn: Connection,
    }

    pub(super) struct Pool(Mutex<Vec<Reader>>);

    impl Pool {
        pub(super) const fn new() -> Self {
            Self(Mutex::new(Vec::new()))
        }

        pub(super) fn read<T>(
            &self,
            path: &Path,
            read: impl FnOnce(&Connection) -> T,
        ) -> Option<T> {
            // A restored database can have the same path as the previous one.
            let meta = path.metadata().ok()?;
            let cached = self.0.lock().ok()?.pop();
            let cached =
                cached.filter(|r| r.path == path && r.device == meta.dev() && r.inode == meta.ino());
            let reader = match cached {
                Some(reader) => reader,
                None => {
                    let conn =
                        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
                    conn.pragma_update(None, "cache_size", -256).ok()?;
                    Reader {
                        path: path.to_owned(),
                        device: meta.dev(),
                        inode: meta.ino(),
                        conn,
                    }
                }
            };
            let value = read(&reader.conn);
            // Shell, domain and thread subscriptions can wake concurrently.
            if reader.conn.is_autocommit()
                && let Ok(mut idle) = self.0.lock()
                && idle.len() < 3
            {
                idle.push(reader);
            }
            Some(value)
        }
    }
}

fn snake_to_camel(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut upper = false;
    for c in s.chars() {
        if c == '_' {
            upper = true;
        } else if upper {
            out.extend(c.to_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }
    out
}

fn row_value(v: rusqlite::types::ValueRef<'_>, parse_json: bool, to_bool: bool) -> Value {
    match v {
        rusqlite::types::ValueRef::Null => Value::Null,
        rusqlite::types::ValueRef::Integer(n) => {
            if to_bool {
                Value::Bool(n != 0)
            } else {
                json!(n)
            }
        }
        rusqlite::types::ValueRef::Real(f) => json!(f),
        rusqlite::types::ValueRef::Text(t) => {
            let s = String::from_utf8_lossy(t).into_owned();
            if parse_json {
                serde_json::from_str(&s).unwrap_or(Value::Null)
            } else {
                Value::String(s)
            }
        }
        rusqlite::types::ValueRef::Blob(b) => {
            json!(b.iter().map(|x| *x).collect::<Vec<u8>>())
        }
    }
}

/// Read a table into wire objects. `renames` overrides the default
/// snake_case->camelCase key, `json_cols` are `*_json` columns whose contents
/// are parsed (key emitted without the suffix), `bool_cols` are 0/1 integers
/// emitted as booleans.
pub(crate) fn query_objects(
    conn: &Connection,
    sql: &str,
    renames: &[(&str, &str)],
    json_cols: &[&str],
    bool_cols: &[&str],
) -> Vec<Value> {
    query_objects_with_params(conn, sql, [], renames, json_cols, bool_cols)
}

fn query_objects_with_params(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
    renames: &[(&str, &str)],
    json_cols: &[&str],
    bool_cols: &[&str],
) -> Vec<Value> {
    let Ok(mut stmt) = conn.prepare(sql) else {
        return Vec::new();
    };
    let names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
    let Ok(mut rows) = stmt.query(params) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    while let Ok(Some(row)) = rows.next() {
        let mut obj = Map::new();
        for (i, name) in names.iter().enumerate() {
            let col = name.as_str();
            if col == "row_id" {
                continue;
            }
            let key: String = renames
                .iter()
                .find(|(c, _)| *c == col)
                .map(|(_, k)| k.to_string())
                .unwrap_or_else(|| {
                    if let Some(base) = col.strip_suffix("_json") {
                        snake_to_camel(base)
                    } else {
                        snake_to_camel(col)
                    }
                });
            if key.is_empty() {
                continue;
            }
            let Ok(v) = row.get_ref(i) else { continue };
            let val = row_value(
                v,
                col.ends_with("_json") || json_cols.contains(&col),
                bool_cols.contains(&col),
            );
            obj.insert(key, val);
        }
        out.push(Value::Object(obj));
    }
    out
}

fn get<'a>(v: &'a Value, k: &str) -> &'a Value {
    v.get(k).unwrap_or(&Value::Null)
}

fn is_present(v: &Value) -> bool {
    !v.is_null()
}

fn load_spaces(conn: &Connection) -> Vec<Value> {
    query_objects(
        conn,
        "SELECT space_id AS id, name, icon, sort_order, created_at, updated_at, deleted_at \
         FROM projection_spaces ORDER BY sort_order, space_id",
        &[],
        &[],
        &[],
    )
}

fn load_projects(conn: &Connection) -> Vec<Value> {
    query_objects(
        conn,
        "SELECT project_id AS id, kind, title, workspace_root, scripts_json, \
         default_model_selection_json, is_pinned, space_id, additional_folders_json, \
         created_at, updated_at, deleted_at \
         FROM projection_projects ORDER BY created_at, project_id",
        &[],
        &[],
        &["is_pinned"],
    )
}

/// Mirrors upstream `derivePendingThreadRequestIds` over a present pending
/// interaction projection: only `pending`/`retryable` rows count, and each
/// `(requestId, lifecycleGeneration)` pair is one open request.
fn derive_pending_request_counts(pending_interactions: &[Value]) -> (usize, usize) {
    let mut approvals: HashMap<String, String> = HashMap::new();
    let mut user_inputs: HashMap<String, String> = HashMap::new();
    for interaction in pending_interactions {
        if !matches!(
            get(interaction, "status").as_str(),
            Some("pending" | "retryable")
        ) {
            continue;
        }
        let Some(request_id) = get(interaction, "requestId").as_str() else {
            continue;
        };
        let lifecycle_generation = get(interaction, "lifecycleGeneration")
            .as_str()
            .unwrap_or("legacy");
        let key = format!("{request_id}\0{lifecycle_generation}");
        let open = if get(interaction, "interactionKind").as_str() == Some("approval") {
            &mut approvals
        } else {
            &mut user_inputs
        };
        open.insert(key, request_id.to_string());
    }
    (approvals.len(), user_inputs.len())
}

/// Mirrors upstream `resolveLatestProposedPlan`: prefer the newest plan of the
/// latest turn, otherwise the newest plan of the thread; a plan is actionable
/// until its `implementedAt` is set.
fn latest_proposed_plan_is_actionable(proposed_plans: &[Value], latest_turn: &Value) -> bool {
    let sort_newest_last = |plans: &mut Vec<&Value>| {
        plans.sort_by(|left, right| {
            get(left, "updatedAt")
                .as_str()
                .unwrap_or("")
                .cmp(get(right, "updatedAt").as_str().unwrap_or(""))
                .then_with(|| {
                    get(left, "id")
                        .as_str()
                        .unwrap_or("")
                        .cmp(get(right, "id").as_str().unwrap_or(""))
                })
        });
    };
    let matching_turn_plan = get(latest_turn, "turnId")
        .as_str()
        .filter(|turn_id| !turn_id.is_empty())
        .and_then(|turn_id| {
            let mut matching: Vec<&Value> = proposed_plans
                .iter()
                .filter(|plan| get(plan, "turnId").as_str() == Some(turn_id))
                .collect();
            sort_newest_last(&mut matching);
            matching.last().copied()
        });
    let latest_plan = matching_turn_plan.or_else(|| {
        let mut all: Vec<&Value> = proposed_plans.iter().collect();
        sort_newest_last(&mut all);
        all.last().copied()
    });
    latest_plan.is_some_and(|plan| get(plan, "implementedAt").is_null())
}

fn latest_user_message_at(messages: &[Value]) -> Option<String> {
    let mut latest: Option<&str> = None;
    for message in messages {
        if get(message, "role").as_str() != Some("user") {
            continue;
        }
        let Some(created_at) = get(message, "createdAt").as_str() else {
            continue;
        };
        if latest.is_none_or(|current| created_at > current) {
            latest = Some(created_at);
        }
    }
    latest.map(str::to_string)
}

/// Full snapshots and thread detail derive the thread summary fields from the
/// projected rows (`deriveThreadSummaryMetadata` upstream) rather than reading
/// the persisted summary columns. Shell snapshots keep the stored columns.
fn apply_derived_thread_summary(thread: &mut Value) {
    let Some(obj) = thread.as_object_mut() else {
        return;
    };
    let messages = obj
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let pending_interactions = obj
        .get("pendingInteractions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let proposed_plans = obj
        .get("proposedPlans")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let latest_turn = obj
        .get("latestTurn")
        .cloned()
        .unwrap_or(Value::Null);
    let (pending_approvals, pending_user_inputs) =
        derive_pending_request_counts(&pending_interactions);
    let latest_user_at = latest_user_message_at(&messages);
    let actionable = latest_proposed_plan_is_actionable(&proposed_plans, &latest_turn);
    obj.insert(
        "latestUserMessageAt".into(),
        latest_user_at.map(Value::String).unwrap_or(Value::Null),
    );
    obj.insert(
        "hasPendingApprovals".into(),
        Value::Bool(pending_approvals > 0),
    );
    obj.insert(
        "hasPendingUserInput".into(),
        Value::Bool(pending_user_inputs > 0),
    );
    obj.insert("hasActionableProposedPlan".into(), Value::Bool(actionable));
}

fn load_turn_objects(conn: &Connection, thread_id: &str) -> Vec<Value> {
    let sql = "SELECT turn_id, pending_message_id, assistant_message_id, state, requested_at, \
         started_at, completed_at, checkpoint_turn_count, checkpoint_ref, checkpoint_status, \
         checkpoint_files_json, source_proposed_plan_thread_id, source_proposed_plan_id, \
         started_without_git_workspace \
         FROM projection_turns WHERE thread_id = ?1 ORDER BY requested_at, row_id";
    let Ok(mut stmt) = conn.prepare(sql) else {
        return Vec::new();
    };
    let names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
    let Ok(mut rows) = stmt.query([thread_id]) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    while let Ok(Some(row)) = rows.next() {
        let mut obj = Map::new();
        let mut source_plan_thread = Value::Null;
        let mut source_plan_id = Value::Null;
        for (i, col) in names.iter().enumerate() {
            let Ok(v) = row.get_ref(i) else { continue };
            match col.as_str() {
                "source_proposed_plan_thread_id" => source_plan_thread = row_value(v, false, false),
                "source_proposed_plan_id" => source_plan_id = row_value(v, false, false),
                "checkpoint_turn_count" | "started_without_git_workspace" => {
                    let key = if col.as_str() == "started_without_git_workspace" {
                        "startedWithoutGitWorkspace"
                    } else {
                        "checkpointTurnCount"
                    };
                    obj.insert(
                        key.into(),
                        row_value(v, false, col.as_str() == "started_without_git_workspace"),
                    );
                }
                "checkpoint_files_json" => {
                    obj.insert("checkpointFiles".into(), row_value(v, true, false));
                }
                "checkpoint_ref" => {
                    obj.insert("checkpointRef".into(), row_value(v, false, false));
                }
                "checkpoint_status" => {
                    obj.insert("checkpointStatus".into(), row_value(v, false, false));
                }
                "pending_message_id" => {
                    obj.insert("pendingMessageId".into(), row_value(v, false, false));
                }
                "assistant_message_id" => {
                    obj.insert("assistantMessageId".into(), row_value(v, false, false));
                }
                c => {
                    obj.insert(snake_to_camel(c), row_value(v, false, false));
                }
            }
        }
        if is_present(&source_plan_thread) && is_present(&source_plan_id) {
            obj.insert(
                "sourceProposedPlan".into(),
                json!({"threadId": source_plan_thread, "planId": source_plan_id}),
            );
        }
        out.push(Value::Object(obj));
    }
    out
}

fn project_latest_turn(turn: &Value) -> Value {
    let state = match get(turn, "state").as_str() {
        Some("error") => "error",
        Some("interrupted") => "interrupted",
        Some("completed") => "completed",
        _ => "running",
    };
    let mut obj = Map::new();
    obj.insert("turnId".into(), get(turn, "turnId").clone());
    obj.insert("state".into(), json!(state));
    obj.insert("requestedAt".into(), get(turn, "requestedAt").clone());
    obj.insert("startedAt".into(), get(turn, "startedAt").clone());
    obj.insert("completedAt".into(), get(turn, "completedAt").clone());
    obj.insert(
        "assistantMessageId".into(),
        get(turn, "assistantMessageId").clone(),
    );
    if let Some(source) = turn.get("sourceProposedPlan") {
        if !source.is_null() {
            obj.insert("sourceProposedPlan".into(), source.clone());
        }
    }
    Value::Object(obj)
}

/// Mirrors upstream `getLatestTurnRowByThread`: newest bound turn by
/// `(requested_at DESC, turn_id DESC)`; unbound pending turns never surface as
/// a latest turn, and non-terminal persisted states collapse to `running`.
fn select_latest_turn(turns: &[Value]) -> Value {
    let mut best: Option<(&str, &str, &Value)> = None;
    for turn in turns {
        let Some(turn_id) = get(turn, "turnId").as_str().filter(|id| !id.is_empty()) else {
            continue;
        };
        let requested_at = get(turn, "requestedAt").as_str().unwrap_or("");
        let candidate = (requested_at, turn_id, turn);
        if best
            .is_some_and(|(best_req, best_id, _)| (candidate.0, candidate.1) <= (best_req, best_id))
        {
            continue;
        }
        best = Some(candidate);
    }
    best.map(|(_, _, turn)| project_latest_turn(turn))
        .unwrap_or(Value::Null)
}

fn project_checkpoint(turn: &Value) -> Option<Value> {
    let checkpoint_turn_count = get(turn, "checkpointTurnCount");
    if checkpoint_turn_count.is_null() {
        return None;
    }
    let completed_at = get(turn, "completedAt");
    let started_at = get(turn, "startedAt");
    let status = get(turn, "checkpointStatus");
    let checkpoint_ref = get(turn, "checkpointRef");
    let provider_diff_placeholder = status.as_str() == Some("missing")
        && checkpoint_ref
            .as_str()
            .is_some_and(|value| value.starts_with("provider-diff:"));
    if completed_at.is_null() && !provider_diff_placeholder {
        return None;
    }
    let resolved_completed_at = if !completed_at.is_null() {
        completed_at.clone()
    } else if !started_at.is_null() {
        started_at.clone()
    } else {
        get(turn, "requestedAt").clone()
    };
    let files = match get(turn, "checkpointFiles") {
        value if value.is_array() => value.clone(),
        _ => json!([]),
    };
    let mut obj = Map::new();
    obj.insert("turnId".into(), get(turn, "turnId").clone());
    obj.insert("checkpointTurnCount".into(), checkpoint_turn_count.clone());
    obj.insert("checkpointRef".into(), checkpoint_ref.clone());
    obj.insert("status".into(), status.clone());
    obj.insert("files".into(), files);
    obj.insert(
        "assistantMessageId".into(),
        get(turn, "assistantMessageId").clone(),
    );
    if started_at.as_str().is_some_and(|value| !value.is_empty()) {
        obj.insert("startedAt".into(), started_at.clone());
    }
    obj.insert("completedAt".into(), resolved_completed_at);
    Some(Value::Object(obj))
}

fn load_checkpoints(turns: &[Value]) -> Vec<Value> {
    let mut out: Vec<(i64, Value)> = turns
        .iter()
        .filter_map(|turn| {
            project_checkpoint(turn).map(|checkpoint| {
                (
                    get(turn, "checkpointTurnCount").as_i64().unwrap_or(0),
                    checkpoint,
                )
            })
        })
        .collect();
    out.sort_by_key(|(count, _)| *count);
    out.into_iter().map(|(_, checkpoint)| checkpoint).collect()
}

fn load_pending_interactions(conn: &Connection, thread_id: &str) -> Vec<Value> {
    query_objects(
        conn,
        &format!(
            "SELECT interaction_kind, request_id, thread_id, turn_id, lifecycle_generation, status, \
             decision, response_command_id, response_requested_at, created_at, \
             resolved_at FROM projection_pending_interactions \
             WHERE thread_id = '{}' AND status <> 'confirmed' \
             ORDER BY created_at, interaction_kind, request_id",
            thread_id.replace('\'', "''")
        ),
        &[],
        &[],
        &[],
    )
}

fn decode_json_string(raw: &str) -> Option<String> {
    serde_json::from_str::<String>(raw).ok()
}

/// Message-body chunks ordered by causal event sequence. `text_json` stores a
/// JSON-encoded string so embedded NULs and UTF-16 code units survive SQLite.
fn load_message_text_chunks(
    conn: &Connection,
    thread_id: &str,
) -> (HashMap<String, Vec<String>>, HashMap<(String, i64), Vec<String>>) {
    let mut body_chunks: HashMap<String, Vec<String>> = HashMap::new();
    let mut segment_chunks: HashMap<(String, i64), Vec<String>> = HashMap::new();
    let Ok(mut stmt) = conn.prepare(
        "SELECT message_id, segment_sequence, text_json FROM message_text_chunks \
         WHERE thread_id = ?1 ORDER BY message_id, event_sequence",
    ) else {
        return (body_chunks, segment_chunks);
    };
    let Ok(mut rows) = stmt.query([thread_id]) else {
        return (body_chunks, segment_chunks);
    };
    while let Ok(Some(row)) = rows.next() {
        let (Ok(message_id), Ok(raw)) =
            (row.get::<_, String>(0), row.get::<_, String>(2))
        else {
            continue;
        };
        let text = decode_json_string(&raw).unwrap_or(raw);
        body_chunks
            .entry(message_id.clone())
            .or_default()
            .push(text.clone());
        if let Ok(Some(sequence)) = row.get::<_, Option<i64>>(1) {
            segment_chunks
                .entry((message_id, sequence))
                .or_default()
                .push(text);
        }
    }
    (body_chunks, segment_chunks)
}

/// Grouped `message_text_segments` for one thread, each segment's text joined
/// from its JSON-encoded body and streaming chunks in causal order.
fn load_message_segments(
    conn: &Connection,
    thread_id: &str,
    segment_chunks: &HashMap<(String, i64), Vec<String>>,
) -> HashMap<String, Vec<Value>> {
    let mut by_message: HashMap<String, Vec<Value>> = HashMap::new();
    let Ok(mut stmt) = conn.prepare(
        "SELECT s.message_id, s.sequence, s.started_at, \
           COALESCE((SELECT c.updated_at FROM message_text_chunks AS c \
             WHERE c.thread_id = s.thread_id AND c.message_id = s.message_id \
               AND c.segment_sequence = s.sequence \
             ORDER BY c.event_sequence DESC LIMIT 1), s.ended_at), \
           s.text, s.text_json \
         FROM message_text_segments AS s WHERE s.thread_id = ?1 \
         ORDER BY s.sequence ASC, s.message_id ASC",
    ) else {
        return by_message;
    };
    let Ok(mut rows) = stmt.query([thread_id]) else {
        return by_message;
    };
    while let Ok(Some(row)) = rows.next() {
        let Ok(message_id) = row.get::<_, String>(0) else {
            continue;
        };
        let sequence = row.get::<_, Option<i64>>(1).ok().flatten().unwrap_or(0);
        let started_at = row.get::<_, Option<String>>(2).ok().flatten().unwrap_or_default();
        let ended_at = row.get::<_, Option<String>>(3).ok().flatten().unwrap_or_default();
        let text_column = row.get::<_, Option<String>>(4).ok().flatten().unwrap_or_default();
        let encoded = row.get::<_, Option<String>>(5).ok().flatten();
        let mut text = encoded
            .as_deref()
            .and_then(decode_json_string)
            .unwrap_or(text_column);
        if let Some(chunks) = segment_chunks.get(&(message_id.clone(), sequence)) {
            for chunk in chunks {
                text.push_str(chunk);
            }
        }
        by_message.entry(message_id).or_default().push(json!({
            "sequence": sequence,
            "startedAt": started_at,
            "endedAt": ended_at,
            "text": text,
        }));
    }
    by_message
}

pub(crate) fn load_thread_messages(
    conn: &Connection,
    thread_id: &str,
    link_turn_requests: bool,
) -> Vec<Value> {
    let escaped = thread_id.replace('\'', "''");
    let messages = query_objects(
        conn,
        &format!(
            "SELECT message_id AS id, turn_id, role, text, is_streaming, created_at, \
             updated_at, attachments_json, source, skills_json, mentions_json, \
             dispatch_mode, dispatch_origin, sequence, starts_new_turn, \
             async_user_input_json, text_json AS encoded_text \
             FROM ( \
               SELECT thread_id, message_id FROM projection_thread_messages \
               WHERE thread_id = '{escaped}' \
               ORDER BY sequence DESC, created_at DESC, message_id DESC \
               LIMIT {MAX_THREAD_MESSAGES} \
             ) AS tail \
             JOIN projection_thread_messages USING (thread_id, message_id) \
             WHERE thread_id = '{escaped}' \
             ORDER BY CASE WHEN sequence IS NULL THEN 0 ELSE 1 END, \
             sequence, created_at, message_id",
        ),
        &[("is_streaming", "streaming"), ("sequence", "")],
        &[],
        &["is_streaming", "starts_new_turn"],
    );
    let (body_chunks, segment_chunks) = load_message_text_chunks(conn, thread_id);
    let segments_by_message = load_message_segments(conn, thread_id, &segment_chunks);
    // Client detail snapshots link a user message to the turn accepted for
    // it even before `thread.message.user.bind-turn` rewrites the message
    // row. Without this, a provider that fails before launch leaves the
    // transcript waiting for attribution that can never arrive.
    let mut requested_turn_by_message = HashMap::new();
    if link_turn_requests
        && let Ok(mut stmt) = conn.prepare(
            "SELECT pending_message_id, turn_id FROM projection_turns \
             WHERE thread_id = ?1 AND turn_id IS NOT NULL AND pending_message_id IS NOT NULL",
        )
        && let Ok(mut rows) = stmt.query([thread_id])
    {
        while let Ok(Some(row)) = rows.next() {
            if let (Ok(message_id), Ok(turn_id)) =
                (row.get::<_, String>(0), row.get::<_, String>(1))
            {
                requested_turn_by_message.insert(message_id, turn_id);
            }
        }
    }
    let mut out = Vec::with_capacity(messages.len());
    for message in &messages {
        let Some(obj) = message.as_object() else {
            continue;
        };
        let raw_id = obj.get("id").cloned().unwrap_or(Value::Null);
        let message_id = raw_id.as_str().unwrap_or_default().to_string();
        let streaming = obj.get("streaming").and_then(Value::as_bool).unwrap_or(false);
        let text_column = obj
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let encoded = obj
            .get("encodedText")
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut joined = encoded
            .as_deref()
            .and_then(decode_json_string)
            .unwrap_or(text_column);
        // Streaming rows persist their body as deltas in message_text_chunks;
        // settled rows keep the full body in `text`/`text_json`.
        if streaming && let Some(chunks) = body_chunks.get(&message_id) {
            for chunk in chunks {
                joined.push_str(chunk);
            }
        }
        let starts_new_turn = obj.get("startsNewTurn").and_then(Value::as_bool);
        let mut turn_id = obj.get("turnId").cloned().unwrap_or(Value::Null);
        if link_turn_requests
            && turn_id.is_null()
            && obj.get("role").and_then(Value::as_str) == Some("user")
            && starts_new_turn != Some(false)
            && let Some(bound) = requested_turn_by_message.get(&message_id)
        {
            turn_id = json!(bound);
        }
        let mut dispatch_origin = obj
            .get("dispatchOrigin")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        // Legacy gateway rows predate the contract literal set
        // (user|automation|agent); normalize so the wire decodes.
        if dispatch_origin == "agentGateway" {
            dispatch_origin = "agent".to_string();
        }
        let mut projected = Map::new();
        insert_projected_message(
            &mut projected,
            obj,
            &message_id,
            joined,
            &segments_by_message,
            streaming,
            starts_new_turn,
            turn_id,
            &dispatch_origin,
        );
        out.push(Value::Object(projected));
    }
    out
}

fn insert_projected_message(
    projected: &mut Map<String, Value>,
    obj: &Map<String, Value>,
    message_id: &str,
    joined: String,
    segments_by_message: &HashMap<String, Vec<Value>>,
    streaming: bool,
    starts_new_turn: Option<bool>,
    turn_id: Value,
    dispatch_origin: &str,
) {
    projected.insert("id".into(), obj.get("id").cloned().unwrap_or(Value::Null));
    projected.insert("role".into(), obj.get("role").cloned().unwrap_or(Value::Null));
    projected.insert("text".into(), json!(joined));
    if let Some(segments) = segments_by_message.get(message_id)
        && !segments.is_empty()
    {
        projected.insert("textSegments".into(), json!(segments));
    }
    for key in ["asyncUserInput", "attachments", "skills", "mentions"] {
        if let Some(value) = obj.get(key)
            && !value.is_null()
        {
            projected.insert(key.into(), value.clone());
        }
    }
    if !dispatch_origin.is_empty() {
        projected.insert("dispatchOrigin".into(), json!(dispatch_origin));
    }
    if let Some(mode) = obj
        .get("dispatchMode")
        .and_then(Value::as_str)
        .filter(|mode| !mode.is_empty())
    {
        projected.insert("dispatchMode".into(), json!(mode));
    }
    if let Some(starts_new_turn) = starts_new_turn {
        projected.insert("startsNewTurn".into(), json!(starts_new_turn));
    }
    projected.insert("turnId".into(), turn_id);
    projected.insert("streaming".into(), Value::Bool(streaming));
    let source = obj
        .get("source")
        .and_then(Value::as_str)
        .filter(|source| !source.is_empty())
        .unwrap_or("native");
    projected.insert("source".into(), json!(source));
    projected.insert(
        "createdAt".into(),
        obj.get("createdAt").cloned().unwrap_or(Value::Null),
    );
    projected.insert(
        "updatedAt".into(),
        obj.get("updatedAt").cloned().unwrap_or(Value::Null),
    );
}

/// Link sources a stored `pull_requests_json` row may carry. Upstream refuses a whole
/// stored list when any entry fails to decode, so an older build never writes back a
/// partially understood list; readers then fall back to the legacy single slot.
const PULL_REQUEST_LINK_SOURCES: &[&str] =
    &["created", "agent", "user", "checkout", "discovered", "legacy"];

fn is_trimmed_non_empty_str(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty())
}

/// Structural decode of one `OrchestrationThreadPullRequest`. Optional fields are
/// validated only when present, matching upstream's decode-or-reject behavior closely
/// enough for the snapshot fallback.
fn is_stored_pull_request(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    let Some(number) = obj.get("number").and_then(Value::as_u64) else {
        return false;
    };
    if number == 0
        || !is_trimmed_non_empty_str(obj.get("title"))
        || obj.get("url").and_then(Value::as_str).is_none()
        || !is_trimmed_non_empty_str(obj.get("baseBranch"))
        || !is_trimmed_non_empty_str(obj.get("headBranch"))
        || !matches!(
            obj.get("state").and_then(Value::as_str),
            Some("open" | "closed" | "merged")
        )
    {
        return false;
    }
    if obj.get("isDraft").is_some_and(|v| !v.is_boolean()) {
        return false;
    }
    if let Some(mergeability) = obj.get("mergeability") {
        if !matches!(
            mergeability.as_str(),
            Some("mergeable" | "conflicting" | "unknown")
        ) {
            return false;
        }
    }
    for key in ["additions", "deletions", "changedFiles"] {
        if let Some(v) = obj.get(key) {
            if !v.is_null() && !v.is_u64() {
                return false;
            }
        }
    }
    true
}

fn is_stored_pull_request_link(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    is_stored_pull_request(obj.get("pullRequest").unwrap_or(&Value::Null))
        && obj
            .get("source")
            .and_then(Value::as_str)
            .is_some_and(|source| PULL_REQUEST_LINK_SOURCES.contains(&source))
        && obj.get("linkedAt").and_then(Value::as_str).is_some()
        && obj
            .get("dismissedAt")
            .is_none_or(|dismissed| dismissed.is_null() || dismissed.is_string())
}

/// `null` when the stored column is absent, not an array, or holds any entry this
/// build cannot decode.
fn decode_stored_pull_request_links(value: &Value) -> Option<Vec<Value>> {
    let links = value.as_array()?;
    if !links.iter().all(is_stored_pull_request_link) {
        return None;
    }
    Some(links.clone())
}

/// Mirrors upstream `resolveStoredPullRequestLinks` / `legacyPullRequestLinks`: a decoded
/// stored list wins; otherwise the single `lastKnownPr` slot becomes one `legacy` link
/// stamped with the thread's `updated_at`, so readers never lose that PR.
fn resolve_stored_pull_request_links(
    pull_requests: Option<&Value>,
    last_known_pr: &Value,
    updated_at: &Value,
) -> Vec<Value> {
    if let Some(links) = pull_requests.and_then(decode_stored_pull_request_links) {
        return links;
    }
    if last_known_pr.is_object() {
        return vec![json!({
            "pullRequest": last_known_pr,
            "source": "legacy",
            "linkedAt": updated_at,
        })];
    }
    Vec::new()
}

fn nullable_field(row: &Value, key: &str) -> Value {
    row.get(key).cloned().unwrap_or(Value::Null)
}

fn non_null_field<'a>(row: &'a Value, key: &str) -> Option<&'a Value> {
    row.get(key).filter(|value| !value.is_null())
}

fn bool_field(row: &Value, key: &str) -> bool {
    row.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// Mirrors upstream `toProjectedSession`: provider session/thread internals are
/// not wire fields, while optional provider identity fields appear only when
/// present.
fn project_session(row: &Value) -> Value {
    let mut out = Map::new();
    out.insert("threadId".into(), nullable_field(row, "threadId"));
    out.insert("status".into(), nullable_field(row, "status"));
    out.insert("providerName".into(), nullable_field(row, "providerName"));
    if let Some(instance_id) = row
        .get("providerInstanceId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        out.insert("providerInstanceId".into(), json!(instance_id));
    }
    if let Some(steering) = row
        .get("supportsNativeTurnSteering")
        .filter(|value| !value.is_null())
    {
        out.insert("supportsNativeTurnSteering".into(), steering.clone());
    }
    out.insert("runtimeMode".into(), nullable_field(row, "runtimeMode"));
    out.insert("activeTurnId".into(), nullable_field(row, "activeTurnId"));
    out.insert("lastError".into(), nullable_field(row, "lastError"));
    out.insert(
        "lastActivityAt".into(),
        nullable_field(row, "lastActivityAt"),
    );
    out.insert("lastProgressAt".into(), nullable_field(row, "lastProgressAt"));
    out.insert("updatedAt".into(), nullable_field(row, "updatedAt"));
    Value::Object(out)
}

/// Mirrors upstream `toProjectedActivity`: `sequence` and `sequenceSource`
/// are optional wire fields and are omitted when absent.
fn project_activity(row: &Value) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), nullable_field(row, "id"));
    out.insert("tone".into(), nullable_field(row, "tone"));
    out.insert("kind".into(), nullable_field(row, "kind"));
    out.insert("summary".into(), nullable_field(row, "summary"));
    out.insert("payload".into(), nullable_field(row, "payload"));
    out.insert("turnId".into(), nullable_field(row, "turnId"));
    if let Some(sequence) = row.get("sequence").and_then(Value::as_i64) {
        out.insert("sequence".into(), json!(sequence));
    }
    if row.get("sequenceSource").and_then(Value::as_str) == Some("orchestration") {
        out.insert("sequenceSource".into(), json!("orchestration"));
    }
    out.insert("createdAt".into(), nullable_field(row, "createdAt"));
    Value::Object(out)
}

fn load_threads(conn: &Connection, link_turn_requests: bool) -> Vec<Value> {
    load_threads_filtered(conn, link_turn_requests, None)
}

fn load_threads_filtered(
    conn: &Connection,
    link_turn_requests: bool,
    thread_id: Option<&str>,
) -> Vec<Value> {
    let cols = "thread_id AS id, project_id, title, branch, worktree_path, latest_turn_id, \
        runtime_mode, interaction_mode, model_selection_json, handoff_json, env_mode, \
        fork_source_thread_id, fork_source_message_id, associated_worktree_path, \
        associated_worktree_branch, associated_worktree_ref, archived_at, parent_thread_id, \
        subagent_agent_id, subagent_nickname, subagent_role, latest_user_message_at, \
        latest_human_message_at, has_actionable_proposed_plan, last_known_pr_json, \
        create_branch_flow_completed, sidechat_source_thread_id, sidechat_last_activity_at, \
        sidechat_expired_at, sidechat_context_json, is_pinned, pinned_messages_json, notes, \
        creation_source, source_thread_id, source_turn_id, gateway_operation_id, \
        gateway_operation_index, working_directory, settled_at, goal, goal_started_at, \
        goal_paused_at, goal_achievements_json, claude_cache_review_json, snoozed_until, \
        snooze_reminder_at, usage_limit_recovery_source_json, usage_limit_recovery_json, \
        usage_limit_recovery_cancelled_at, usage_limit_recovery_cancelled_turn_id, \
        usage_limit_recovery_last_reset_at, pull_requests_json, pending_approval_count, \
        pending_user_input_count, created_at, updated_at, deleted_at, \
        EXISTS ( \
          SELECT 1 FROM project_import_origins \
          WHERE project_import_origins.thread_id = projection_threads.thread_id \
            AND project_import_origins.status = 'completed' \
        ) AS is_project_import";
    let (filter, preview_filter) = if thread_id.is_some() {
        ("WHERE thread_id = ?1", "AND threads.thread_id = ?1")
    } else {
        ("", "")
    };
    let sql =
        format!("SELECT {cols} FROM projection_threads {filter} ORDER BY created_at, thread_id");
    // Newest settled assistant reply per live, unarchived thread: one indexed
    // seek for the message, then only the bounded head needed for the preview.
    // A streaming reply is skipped so the preview moves at message boundaries,
    // and a thread with no readable assistant text carries no preview.
    let mut preview_by_thread: HashMap<String, String> = HashMap::new();
    let preview_sql = format!(
        "SELECT latest.thread_id, \
                substr(messages.text, 1, {source}) AS text, \
                coalesce(substr(messages.text, {source_after}, 1) <> '', 0) AS text_truncated, \
                substr(messages.text_json, 1, {encoded}) AS encoded_text, \
                coalesce(substr(messages.text_json, {encoded_after}, 1) <> '', 0) \
                  AS encoded_text_truncated \
         FROM ( \
           SELECT threads.thread_id, ( \
             SELECT candidate.message_id \
             FROM projection_thread_messages AS candidate \
             WHERE candidate.thread_id = threads.thread_id \
               AND candidate.role = 'assistant' \
               AND candidate.is_streaming = 0 \
               AND (candidate.text <> '' OR candidate.text_json IS NOT NULL) \
             ORDER BY candidate.created_at DESC, candidate.message_id DESC \
             LIMIT 1 \
           ) AS message_id \
           FROM projection_threads AS threads \
           WHERE threads.deleted_at IS NULL AND threads.archived_at IS NULL {preview_filter} \
         ) AS latest \
         CROSS JOIN projection_thread_messages AS messages \
         WHERE messages.thread_id = latest.thread_id \
           AND messages.message_id = latest.message_id",
        source = THREAD_LATEST_REPLY_PREVIEW_SOURCE_LENGTH,
        source_after = THREAD_LATEST_REPLY_PREVIEW_SOURCE_LENGTH + 1,
        encoded = THREAD_LATEST_REPLY_PREVIEW_ENCODED_SOURCE_LENGTH,
        encoded_after = THREAD_LATEST_REPLY_PREVIEW_ENCODED_SOURCE_LENGTH + 1,
    );
    if let Ok(mut stmt) = conn.prepare(&preview_sql)
        && let Ok(mut rows) = stmt.query(rusqlite::params_from_iter(thread_id))
    {
        while let Ok(Some(row)) = rows.next() {
            let Ok(thread_id) = row.get::<_, String>(0) else {
                continue;
            };
            let text = row
                .get::<_, Option<String>>(1)
                .ok()
                .flatten()
                .unwrap_or_default();
            let text_truncated = row
                .get::<_, Option<i64>>(2)
                .ok()
                .flatten()
                .unwrap_or(0)
                > 0;
            let encoded_text = row.get::<_, Option<String>>(3).ok().flatten();
            let encoded_text_truncated = row
                .get::<_, Option<i64>>(4)
                .ok()
                .flatten()
                .unwrap_or(0)
                > 0;
            if let Some(preview) = format_thread_latest_reply_preview(
                &text,
                text_truncated,
                encoded_text.as_deref(),
                encoded_text_truncated,
            ) {
                preview_by_thread.insert(thread_id, preview);
            }
        }
    }
    let mut threads = query_objects_with_params(
        conn,
        &sql,
        rusqlite::params_from_iter(thread_id),
        // Keep the raw counts in the output (pendingApprovalCount /
        // pendingUserInputCount) â€” the loop below derives hasPendingApprovals /
        // hasPendingUserInput from them, and the shell can show the numbers.
        &[],
        &[],
        &[
            "is_pinned",
            "has_actionable_proposed_plan",
            "create_branch_flow_completed",
            "is_project_import",
        ],
    );

    for thread in threads.iter_mut() {
        let tid = get(thread, "id").as_str().unwrap_or_default().to_string();
        let live = get(thread, "deletedAt").is_null();
        let Some(tobj) = thread.as_object_mut() else {
            continue;
        };
        // Upstream resolves the stored link list before projecting every surface: the
        // `pull_requests_json` column when it decodes, else the pre-link `last_known_pr_json`
        // slot expressed as one `legacy` link.
        let resolved_pull_requests = resolve_stored_pull_request_links(
            tobj.get("pullRequests"),
            tobj.get("lastKnownPr").unwrap_or(&Value::Null),
            tobj.get("updatedAt").unwrap_or(&Value::Null),
        );
        tobj.insert("pullRequests".into(), json!(resolved_pull_requests));
        // Upstream projects `isProjectImport: true` only for completed imports.
        if tobj.get("isProjectImport").and_then(Value::as_bool) != Some(true) {
            tobj.remove("isProjectImport");
        }
        let approvals = tobj
            .get("pendingApprovalCount")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let user_inputs = tobj
            .get("pendingUserInputCount")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        tobj.insert("hasPendingApprovals".into(), Value::Bool(approvals > 0));
        tobj.insert("hasPendingUserInput".into(), Value::Bool(user_inputs > 0));
        if let Some(preview) = preview_by_thread.get(&tid) {
            tobj.insert("latestReplyPreview".into(), json!(preview));
        }

        let session = {
            let sql = "SELECT thread_id, status, provider_name, provider_session_id, \
                 provider_thread_id, active_turn_id, last_error, runtime_mode, \
                 last_activity_at, last_progress_at, provider_instance_id, \
                 supports_native_turn_steering, updated_at \
                 FROM projection_thread_sessions WHERE thread_id = ?1";
            let mut out = Value::Null;
            if let Ok(mut stmt) = conn.prepare(sql) {
                let names: Vec<String> =
                    stmt.column_names().iter().map(|s| s.to_string()).collect();
                if let Ok(mut rows) = stmt.query([tid.as_str()]) {
                    if let Ok(Some(row)) = rows.next() {
                        let mut obj = Map::new();
                        for (i, c) in names.iter().enumerate() {
                            if let Ok(v) = row.get_ref(i) {
                                obj.insert(
                                    snake_to_camel(c),
                                    row_value(v, false, c == "supports_native_turn_steering"),
                                );
                            }
                        }
                        out = project_session(&Value::Object(obj));
                    }
                }
            }
            out
        };
        tobj.insert("session".into(), session);

        let turns = load_turn_objects(conn, &tid);
        tobj.insert("checkpoints".into(), json!(load_checkpoints(&turns)));
        tobj.insert(
            "latestTurn".into(),
            if live {
                select_latest_turn(&turns)
            } else {
                Value::Null
            },
        );

        tobj.insert(
            "activities".into(),
            if live {
                let rows = query_objects(
                    conn,
                    &format!(
                        "SELECT activity_id AS id, turn_id, tone, kind, summary, payload_json, \
                         created_at, sequence, \
                         CASE WHEN sequence IS NOT NULL AND EXISTS ( \
                           SELECT 1 FROM orchestration_events AS appended \
                           WHERE appended.sequence = projection_thread_activities.sequence \
                             AND appended.event_type = 'thread.activity-appended' \
                             AND json_extract(appended.payload_json, '$.activity.id') = activity_id \
                             AND json_extract(appended.payload_json, '$.activity.sequence') IS NULL \
                         ) THEN 'orchestration' END AS sequenceSource \
                         FROM projection_thread_activities \
                         WHERE thread_id = '{}' ORDER BY created_at, activity_id",
                        tid.replace('\'', "''")
                    ),
                    &[],
                    &[],
                    &[],
                );
                json!(rows.iter().map(project_activity).collect::<Vec<_>>())
            } else {
                json!([])
            },
        );
        tobj.insert(
            "messages".into(),
            if live {
                json!(load_thread_messages(conn, &tid, link_turn_requests))
            } else {
                json!([])
            },
        );
        tobj.insert(
            "pendingInteractions".into(),
            json!(load_pending_interactions(conn, &tid)),
        );
        tobj.insert(
            "proposedPlans".into(),
            json!(query_objects(
                conn,
                &format!(
                    "SELECT plan_id AS id, turn_id, plan_markdown, implemented_at, \
                     implementation_thread_id, created_at, updated_at \
                     FROM projection_thread_proposed_plans \
                     WHERE thread_id = '{}' ORDER BY created_at, plan_id",
                    tid.replace('\'', "''")
                ),
                &[],
                &[],
                &[],
            )),
        );
        tobj.insert(
            "activeTools".into(),
            if live {
                json!(query_objects(
                    conn,
                    &format!(
                        "SELECT item_id, turn_id, started_at, started_event_id \
                         FROM projection_thread_active_tools WHERE thread_id = '{}'",
                        tid.replace('\'', "''")
                    ),
                    &[
                        ("item_id", "itemId"),
                        ("started_event_id", "startedEventId")
                    ],
                    &[],
                    &[],
                ))
            } else {
                json!([])
            },
        );
    }
    threads
}

/// Upstream `REQUIRED_SNAPSHOT_PROJECTORS`: the snapshot fence is the minimum
/// applied cursor among these projectors, never the highest metadata row.
pub(crate) const REQUIRED_SNAPSHOT_PROJECTORS: &[&str] = &[
    "projection.hot",
    "projection.thread-shell-summaries",
];

const PROJECTION_STATE_INCOMPLETE_CODE: &str = "ORCHESTRATION_PROJECTION_STATE_INCOMPLETE";

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectionStateIncomplete {
    missing_projectors: Vec<String>,
    known_projectors: Vec<String>,
}

impl ProjectionStateIncomplete {
    fn message(&self) -> String {
        let present = if self.known_projectors.is_empty() {
            "none".to_string()
        } else {
            self.known_projectors.join(", ")
        };
        format!(
            "Projection state is incomplete: missing cursor rows for {} \
             (present: {}). The snapshot sequence cannot be derived; restart the server \
             so the projection bootstrap can rebuild the missing cursors, or run repair \
             local state.",
            self.missing_projectors.join(", "),
            present
        )
    }

    fn into_ws_err(self) -> WsErr {
        WsErr(self.message(), Some(PROJECTION_STATE_INCOMPLETE_CODE))
    }
}

fn projection_state_rows(conn: &Connection) -> Result<Vec<(String, i64)>, WsErr> {
    let mut stmt = conn
        .prepare_cached("SELECT projector, last_applied_sequence FROM projection_state")
        .map_err(|e| err(e.to_string()))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(|e| err(e.to_string()))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| err(e.to_string()))?);
    }
    Ok(out)
}

/// Mirrors upstream `computeSnapshotSequence`: an empty cursor table is a
/// fresh database whose fence is legitimately 0; a non-empty table missing a
/// required cursor is an interrupted projection whose fence is unknowable.
fn compute_snapshot_sequence(
    state_rows: &[(String, i64)],
) -> Result<i64, ProjectionStateIncomplete> {
    if state_rows.is_empty() {
        return Ok(0);
    }
    let sequence_by_projector: HashMap<String, i64> = state_rows
        .iter()
        .map(|(projector, sequence)| (projector.clone(), *sequence))
        .collect();
    let mut min_sequence = i64::MAX;
    let mut missing_projectors = Vec::new();
    for projector in REQUIRED_SNAPSHOT_PROJECTORS {
        let Some(sequence) = sequence_by_projector.get(*projector) else {
            missing_projectors.push((*projector).to_string());
            continue;
        };
        if *sequence < min_sequence {
            min_sequence = *sequence;
        }
    }
    if !missing_projectors.is_empty() {
        return Err(ProjectionStateIncomplete {
            missing_projectors,
            known_projectors: state_rows
                .iter()
                .map(|(projector, _)| projector.clone())
                .collect(),
        });
    }
    Ok(if min_sequence == i64::MAX {
        0
    } else {
        min_sequence
    })
}

pub(crate) fn snapshot_sequence(conn: &Connection) -> Result<i64, WsErr> {
    let rows = projection_state_rows(conn)?;
    compute_snapshot_sequence(&rows).map_err(ProjectionStateIncomplete::into_ws_err)
}

/// Latest rollback/revert event applied at or below the snapshot fence, so
/// clients can discard local messages the history revision removed.
fn history_revision_sequence(conn: &Connection, thread_id: &str, fence: i64) -> i64 {
    conn.query_row(
        "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events \
         WHERE +aggregate_kind = 'thread' AND stream_id = ?1 \
           AND event_type IN ('thread.reverted', 'thread.conversation-rolled-back') \
           AND sequence <= ?2",
        rusqlite::params![thread_id, fence],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

pub(crate) fn now_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as f64 / 1000.0)
        .unwrap_or(0.0);
    // Millisecond-precision ISO without chrono.
    let ms = (secs * 1000.0) as i64;
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (h, m, s, frac) = (
        rem / 3_600_000,
        (rem % 3_600_000) / 60_000,
        (rem % 60_000) / 1000,
        rem % 1000,
    );
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let yy = if mo <= 2 { y + 1 } else { y };
    format!("{yy:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.{frac:03}Z")
}

fn iso_at<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

fn merge_iso(best: &mut Option<String>, candidate: Option<&str>) {
    let Some(candidate) = candidate else { return };
    if best.as_deref().is_none_or(|current| candidate > current) {
        *best = Some(candidate.to_string());
    }
}

fn array_at<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn merge_latest_turn_updated_at(turn: &Value, best: &mut Option<String>) {
    for key in ["requestedAt", "startedAt", "completedAt"] {
        merge_iso(best, iso_at(turn, key));
    }
}

fn merge_session_updated_at(thread: &Value, best: &mut Option<String>) {
    if let Some(session) = thread.get("session") {
        merge_iso(best, iso_at(session, "updatedAt"));
    }
}

/// Base fence shared by every snapshot surface (upstream
/// `collectBaseUpdatedAt`): the newest `updated_at` across spaces, projects,
/// threads, and the projection cursor rows.
fn base_updated_at(
    spaces: &[Value],
    projects: &[Value],
    threads: &[Value],
    state_updated_at: Option<&str>,
) -> Option<String> {
    let mut best = None;
    for row in spaces.iter().chain(projects).chain(threads) {
        merge_iso(&mut best, iso_at(row, "updatedAt"));
    }
    merge_iso(&mut best, state_updated_at);
    best
}

fn snapshot_epoch() -> String {
    "1970-01-01T00:00:00.000Z".to_string()
}

/// Mirrors upstream `historyUpdatedAt` on the latest-turn projection query:
/// once any live thread has a bound turn, every snapshot fence includes the
/// newest lifecycle timestamp across all bound turns, including historical
/// turns and soft-deleted threads that are no longer the visible latest turn.
fn turn_history_updated_at(conn: &Connection) -> Option<String> {
    conn.query_row(
        "SELECT ( \
           SELECT MAX(MAX(requested_at, COALESCE(started_at, requested_at), \
             COALESCE(completed_at, requested_at))) \
           FROM projection_turns WHERE turn_id IS NOT NULL \
         ) \
         WHERE EXISTS ( \
           SELECT 1 FROM projection_threads AS threads \
           JOIN projection_turns AS latest ON latest.thread_id = threads.thread_id \
           WHERE threads.deleted_at IS NULL AND latest.turn_id IS NOT NULL \
         )",
        [],
        |row| row.get::<_, Option<String>>(0),
    )
    .ok()
    .flatten()
    .filter(|value| !value.is_empty())
}

/// Full read-model fence: every projected row family contributes â€” messages
/// and plans by `updatedAt`, activities by `createdAt`, pending interactions
/// by their request/resolve timestamps, checkpoints by `completedAt`, latest
/// turns by their lifecycle timestamps, and sessions by `updatedAt`.
fn read_model_updated_at(
    spaces: &[Value],
    projects: &[Value],
    threads: &[Value],
    state_updated_at: Option<&str>,
    history_updated_at: Option<&str>,
) -> String {
    let mut best = base_updated_at(spaces, projects, threads, state_updated_at);
    merge_iso(&mut best, history_updated_at);
    for thread in threads {
        for message in array_at(thread, "messages") {
            merge_iso(&mut best, iso_at(message, "updatedAt"));
        }
        for plan in array_at(thread, "proposedPlans") {
            merge_iso(&mut best, iso_at(plan, "updatedAt"));
        }
        for activity in array_at(thread, "activities") {
            merge_iso(&mut best, iso_at(activity, "createdAt"));
        }
        for interaction in array_at(thread, "pendingInteractions") {
            for key in ["createdAt", "responseRequestedAt", "resolvedAt"] {
                merge_iso(&mut best, iso_at(interaction, key));
            }
        }
        for checkpoint in array_at(thread, "checkpoints") {
            merge_iso(&mut best, iso_at(checkpoint, "completedAt"));
        }
        if let Some(turn) = thread.get("latestTurn") {
            merge_latest_turn_updated_at(turn, &mut best);
        }
        merge_session_updated_at(thread, &mut best);
    }
    best.unwrap_or_else(snapshot_epoch)
}

/// Shell fence: the shell loads no message, activity, plan, interaction, or
/// checkpoint rows, so only latest turns and sessions extend the base.
fn shell_updated_at(
    snap: &Value,
    state_updated_at: Option<&str>,
    history_updated_at: Option<&str>,
) -> String {
    let empty = [];
    let rows = |key: &str| {
        snap.get(key)
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&empty)
    };
    let mut best = base_updated_at(
        rows("spaces"),
        rows("projects"),
        rows("threads"),
        state_updated_at,
    );
    merge_iso(&mut best, history_updated_at);
    for thread in rows("threads") {
        if let Some(turn) = thread.get("latestTurn") {
            merge_latest_turn_updated_at(turn, &mut best);
        }
        merge_session_updated_at(thread, &mut best);
    }
    best.unwrap_or_else(snapshot_epoch)
}

fn projection_state_updated_at(conn: &Connection) -> Option<String> {
    conn.query_row(
        "SELECT MAX(updated_at) FROM projection_state",
        [],
        |row| row.get::<_, Option<String>>(0),
    )
    .ok()
    .flatten()
    .filter(|value| !value.is_empty())
}

/// Process-wide shell snapshot cache. Every websocket subscriber used to
/// rebuild the full shell (a byte copy of state.sqlite plus a projection
/// re-read) on its own poll timer; a handful of StrictMode-driven overlapping
/// subscriptions multiplied that into continuous copying and lock contention,
/// which starved the very streams the client was waiting on. The cache
/// rebuilds at most once per projection sequence change, single-flight, and
/// hands out the pre-serialized JSON to every subscriber.
static SHELL_SNAPSHOT_CACHE: std::sync::Mutex<Option<(i64, std::sync::Arc<String>)>> =
    std::sync::Mutex::new(None);
static SHELL_SNAPSHOT_REBUILD: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn shell_snapshot_cached() -> Result<Option<(i64, std::sync::Arc<String>)>, WsErr> {
    with_state_reader(cached_snapshot_from_connection).unwrap_or(Ok(None))
}

fn cached_snapshot_from_connection(
    conn: &Connection,
) -> Result<Option<(i64, std::sync::Arc<String>)>, WsErr> {
    let sequence = snapshot_sequence(conn)?;
    if let Ok(cache) = SHELL_SNAPSHOT_CACHE.lock() {
        if let Some((cached_sequence, json)) = cache.as_ref() {
            if *cached_sequence == sequence {
                return Ok(Some((sequence, json.clone())));
            }
        }
    }
    // Single-flight: only one thread rebuilds; the rest either serve the
    // refreshed cache or retry on their next poll tick.
    let Ok(_rebuild) = SHELL_SNAPSHOT_REBUILD.try_lock() else {
        return Ok(None);
    };
    // Re-check after acquiring: another caller may have just refreshed.
    if let Ok(cache) = SHELL_SNAPSHOT_CACHE.lock() {
        if let Some((cached_sequence, json)) = cache.as_ref() {
            if *cached_sequence == sequence {
                return Ok(Some((sequence, json.clone())));
            }
        }
    }
    let snapshot = build_shell_snapshot(conn, false)?;
    let serialized = serde_json::to_string(&snapshot).map_err(|e| err(e.to_string()))?;
    let shared = std::sync::Arc::new(serialized);
    if let Ok(mut cache) = SHELL_SNAPSHOT_CACHE.lock() {
        *cache = Some((sequence, shared.clone()));
    }
    Ok(Some((sequence, shared)))
}

fn read_model(conn: &Connection) -> Result<Value, WsErr> {
    let spaces = load_spaces(conn);
    let projects = load_projects(conn);
    let threads = load_threads(conn, false);
    let sequence = snapshot_sequence(conn)?;
    let state_updated_at = projection_state_updated_at(conn);
    let history_updated_at = turn_history_updated_at(conn);
    Ok(json!({
        "snapshotSequence": sequence,
        "spaces": spaces,
        "projects": projects,
        "threads": threads,
        "updatedAt": read_model_updated_at(
            &spaces,
            &projects,
            &threads,
            state_updated_at.as_deref(),
            history_updated_at.as_deref(),
        ),
    }))
}

pub fn get_snapshot() -> Result<Value, WsErr> {
    let Some(copy) = open_state_copy() else {
        return Err(err("state.sqlite is unavailable"));
    };
    snapshot_from_connection(&copy.conn)
}

pub(crate) fn invalidate_repaired_shell() {
    // A repair can change the projected rows at the same event sequence.
    let _rebuild = SHELL_SNAPSHOT_REBUILD.lock().unwrap_or_else(|e| e.into_inner());
    *SHELL_SNAPSHOT_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

pub(crate) fn snapshot_from_connection(conn: &Connection) -> Result<Value, WsErr> {
    let mut model = read_model(conn)?;
    if let Some(threads) = model.get_mut("threads").and_then(Value::as_array_mut) {
        for thread in threads {
            apply_derived_thread_summary(thread);
            *thread = to_projected_thread(thread, false);
        }
    }
    Ok(model)
}

/// Turns the stored head of a thread's newest assistant reply into the shell's
/// `latestReplyPreview`: one plain-text line capped on a grapheme boundary.
fn format_thread_latest_reply_preview(
    text: &str,
    text_truncated: bool,
    encoded_text: Option<&str>,
    encoded_text_truncated: bool,
) -> Option<String> {
    let mut source_text = text.to_string();
    let mut truncated = text_truncated;
    if let Some(encoded) = encoded_text
        && let Some(decoded) = decode_stored_preview_text(encoded, encoded_text_truncated)
    {
        truncated = encoded_text_truncated
            || utf16_len(&decoded) > THREAD_LATEST_REPLY_PREVIEW_SOURCE_LENGTH;
        source_text = utf16_prefix(&decoded, THREAD_LATEST_REPLY_PREVIEW_SOURCE_LENGTH);
    }
    let plain_text = markdown_to_plain_text(&source_text);
    if plain_text.is_empty() {
        return None;
    }
    // A reply that runs past what was read always ends in an ellipsis, even
    // when its markup left the readable part short.
    let capped_source = if truncated {
        format!("{plain_text}\u{2026}")
    } else {
        plain_text
    };
    Some(truncate_plain_text(
        &capped_source,
        THREAD_LATEST_REPLY_PREVIEW_MAX_LENGTH,
    ))
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn unicode_safe_end_offset(text: &str, requested: usize) -> usize {
    let units: Vec<u16> = text.encode_utf16().collect();
    if requested == 0 || requested >= units.len() {
        return requested;
    }
    let previous = units[requested - 1];
    let next = units[requested];
    if is_high_surrogate(previous) && is_low_surrogate(next) {
        requested - 1
    } else {
        requested
    }
}

fn utf16_prefix(text: &str, max_units: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= max_units {
        return text.to_string();
    }
    let end = unicode_safe_end_offset(text, max_units).min(units.len());
    String::from_utf16_lossy(&units[..end])
}

fn is_high_surrogate(unit: u16) -> bool {
    (0xD800..=0xDBFF).contains(&unit)
}

fn is_low_surrogate(unit: u16) -> bool {
    (0xDC00..=0xDFFF).contains(&unit)
}

// Drop an escape cut by the SQL read limit. The retained prefix still has to
// parse as a JSON string.
fn truncated_json_string_prefix(encoded: &str) -> Option<&str> {
    let bytes = encoded.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut index = 1usize;
    loop {
        if index >= bytes.len() {
            return Some(encoded);
        }
        match bytes[index] {
            b'"' => return None,
            b'\\' => {
                if index + 1 >= bytes.len() {
                    return Some(&encoded[..index]);
                }
                match bytes[index + 1] {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                        index += 2;
                    }
                    b'u' => {
                        let hex_start = index + 2;
                        let remaining = bytes.len().saturating_sub(hex_start);
                        if remaining < 4 {
                            if bytes[hex_start..].iter().all(|b| b.is_ascii_hexdigit()) {
                                return Some(&encoded[..index]);
                            }
                            return None;
                        }
                        if !bytes[hex_start..hex_start + 4]
                            .iter()
                            .all(|b| b.is_ascii_hexdigit())
                        {
                            return None;
                        }
                        index = hex_start + 4;
                    }
                    _ => return None,
                }
            }
            _ => index += 1,
        }
    }
}

fn parse_json_string(raw: &str) -> Option<String> {
    let decoded: Value = serde_json::from_str(raw).ok()?;
    decoded.as_str().map(str::to_string)
}

fn decode_stored_preview_text(encoded: &str, truncated: bool) -> Option<String> {
    if truncated {
        let prefix = truncated_json_string_prefix(encoded)?;
        parse_json_string(&format!("{prefix}\""))
    } else {
        parse_json_string(encoded)
    }
}

fn truncate_plain_text(text: &str, max_length: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= max_length {
        return text.to_string();
    }
    let budget = max_length.saturating_sub(1);
    let window_start = budget.saturating_sub(64);
    let window_end = (budget + 2).min(units.len());
    let window = String::from_utf16_lossy(&units[window_start..window_end]);
    let mut end = window_start;
    let mut offset = 0usize;
    for grapheme in window.as_str().graphemes(true) {
        let boundary = window_start + offset;
        if boundary > budget {
            break;
        }
        end = boundary;
        offset += grapheme.encode_utf16().count();
    }
    if end > units.len() {
        end = units.len();
    }
    if end > 0
        && end < units.len()
        && is_high_surrogate(units[end - 1])
        && is_low_surrogate(units[end])
    {
        end -= 1;
    }
    let prefix = String::from_utf16_lossy(&units[..end]);
    format!("{}\u{2026}", prefix.trim_end())
}

const PROTECTED_CODE_START: char = '\u{E000}';
const PROTECTED_CODE_END: char = '\u{E001}';
const PROTECTED_CODE_START_STR: &str = "\u{E000}";
const PROTECTED_CODE_END_STR: &str = "\u{E001}";

struct CodeProtection {
    segments: Vec<String>,
}

impl CodeProtection {
    fn protect(&mut self, content: &str) -> String {
        let token = format!(
            "{PROTECTED_CODE_START}{}{PROTECTED_CODE_END}",
            self.segments.len()
        );
        self.segments.push(content.to_string());
        token
    }

    fn restore(&self, value: &str) -> String {
        let mut out = String::with_capacity(value.len());
        let mut rest = value;
        while let Some(position) = rest.find(PROTECTED_CODE_START_STR) {
            out.push_str(&rest[..position]);
            let after = &rest[position + PROTECTED_CODE_START_STR.len()..];
            if let Some(end_position) = after.find(PROTECTED_CODE_END_STR) {
                let digits = &after[..end_position];
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                    if let Ok(index) = digits.parse::<usize>() {
                        if let Some(segment) = self.segments.get(index) {
                            out.push_str(segment);
                            rest = &after[end_position + PROTECTED_CODE_END_STR.len()..];
                            continue;
                        }
                    }
                }
            }
            out.push_str(PROTECTED_CODE_START_STR);
            rest = after;
        }
        out.push_str(rest);
        out
    }
}

/// Rich assistant output as one line of readable text: code and escapes stay
/// literal while their markup goes, links keep their label, images drop out,
/// list items become separators, and whitespace runs collapse to one space.
fn markdown_to_plain_text(markdown: &str) -> String {
    let mut protection = CodeProtection {
        segments: Vec::new(),
    };
    let protected_blocks = protect_markdown_fenced_blocks(markdown, &mut protection);
    let protected_escapes = protect_markdown_escapes(&protected_blocks, &mut protection);
    let protected_text = protect_markdown_inline_code(&protected_escapes, &mut protection);
    let reference_labels = collect_markdown_reference_labels(&protected_text);
    let without_reference_definitions = remove_markdown_reference_definitions(&protected_text);
    let mut cleaned = strip_markdown_links(&without_reference_definitions, &reference_labels);
    cleaned = cleaned.replace('`', "");
    cleaned = heading_quote_regex()
        .replace_all(&cleaned, "")
        .into_owned();
    cleaned = list_marker_regex()
        .replace_all(&cleaned, " \u{00B7} ")
        .into_owned();
    cleaned = replace_styled_spans(&cleaned, '*', true, false);
    cleaned = replace_styled_spans(&cleaned, '_', true, true);
    cleaned = replace_styled_spans(&cleaned, '~', true, false);
    cleaned = replace_styled_spans(&cleaned, '*', false, true);
    cleaned = replace_styled_spans(&cleaned, '_', false, true);
    let restored = protection.restore(&cleaned);
    restored
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn heading_quote_regex() -> &'static Regex {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)^[ \t]{0,3}(?:#{1,6}[ \t]+|>[ \t]?)").unwrap()
    });
    &RE
}

fn list_marker_regex() -> &'static Regex {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)^[ \t]{0,3}(?:[-+*]|[0-9]{1,9}[.)])[ \t]+(?:\[[ xX]\][ \t]+)?")
            .unwrap()
    });
    &RE
}

fn list_marker_test_regex() -> &'static Regex {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:[-+*]|[0-9]{1,9}[.)])[ \t]+").unwrap());
    &RE
}

fn reference_definition_regex() -> &'static Regex {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?m)^[ \t]{0,3}\[([^\]\n]+)\]:[ \t]*(?:<[^<>\r\n]*>|[^\s<>]+)(?:[ \t]+(?:"[^"\r\n]*"|'[^'\r\n]*'|\([^)\r\n]*\)))?[ \t]*$"#,
        )
        .unwrap()
    });
    &RE
}

fn markdown_word_char_regex() -> &'static Regex {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[\p{L}\p{N}\p{M}_]$").unwrap());
    &RE
}

fn is_markdown_word_char(ch: char) -> bool {
    if ch.is_ascii() {
        return ch.is_ascii_alphanumeric() || ch == '_';
    }
    let mut buffer = [0u8; 4];
    markdown_word_char_regex().is_match(ch.encode_utf8(&mut buffer))
}

struct OpeningFenceLine {
    container_end: usize,
    fence_char: u8,
    fence_len: usize,
    info_has_backtick: bool,
}

fn parse_opening_fence_line(line: &str) -> Option<OpeningFenceLine> {
    let bytes = line.as_bytes();
    let mut position = 0usize;
    loop {
        let saved = position;
        let mut spaces = 0usize;
        while position < bytes.len()
            && spaces < 3
            && matches!(bytes[position], b' ' | b'\t')
        {
            position += 1;
            spaces += 1;
        }
        if position < bytes.len() && bytes[position] == b'>' {
            position += 1;
            if position < bytes.len() && matches!(bytes[position], b' ' | b'\t') {
                position += 1;
            }
            continue;
        }
        let marker_end = if position < bytes.len() && matches!(bytes[position], b'-' | b'+' | b'*')
        {
            Some(position + 1)
        } else if position < bytes.len() && bytes[position].is_ascii_digit() {
            let mut end = position;
            while end < bytes.len()
                && end - position < 9
                && bytes[end].is_ascii_digit()
            {
                end += 1;
            }
            if end < bytes.len() && matches!(bytes[end], b'.' | b')') {
                Some(end + 1)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(marker_end) = marker_end {
            let mut after_spaces = marker_end;
            while after_spaces < bytes.len() && matches!(bytes[after_spaces], b' ' | b'\t') {
                after_spaces += 1;
            }
            if after_spaces > marker_end {
                position = after_spaces;
                continue;
            }
        }
        position = saved;
        break;
    }
    let mut trailing_spaces = 0usize;
    while position < bytes.len()
        && trailing_spaces < 3
        && matches!(bytes[position], b' ' | b'\t')
    {
        position += 1;
        trailing_spaces += 1;
    }
    let container_end = position;
    let rest = &line[container_end..];
    let fence_bytes = rest.as_bytes();
    let Some(&fence_char) = fence_bytes.first() else {
        return None;
    };
    if fence_char != b'`' && fence_char != b'~' {
        return None;
    }
    let mut fence_len = 0usize;
    while fence_len < fence_bytes.len() && fence_bytes[fence_len] == fence_char {
        fence_len += 1;
    }
    if fence_len < 3 {
        return None;
    }
    let info = &rest[fence_len..];
    Some(OpeningFenceLine {
        container_end,
        fence_char,
        fence_len,
        info_has_backtick: fence_char == b'`' && info.contains('`'),
    })
}

struct OpeningFence {
    line_start: usize,
    content_start: usize,
    quote_depth: usize,
    list_continuation_indent: usize,
    fence_char: u8,
    fence_len: usize,
    info_has_backtick: bool,
}

fn find_opening_fence(text: &str, search_from: usize) -> Option<OpeningFence> {
    let bytes = text.as_bytes();
    let mut line_start = 0usize;
    while line_start < bytes.len() {
        let line_end = text[line_start..]
            .find('\n')
            .map(|offset| line_start + offset)
            .unwrap_or(bytes.len());
        let has_newline = line_end < bytes.len();
        let preceding_newline_ok = (line_start == 0 && search_from == 0)
            || (line_start > 0 && line_start - 1 >= search_from);
        if has_newline && preceding_newline_ok {
            let raw_line = &text[line_start..line_end];
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            if let Some(parsed) = parse_opening_fence_line(line) {
                let container_prefix = &line[..parsed.container_end];
                let quote_depth = container_prefix.bytes().filter(|b| *b == b'>').count();
                let prefix_without_blockquotes = strip_blockquote_markers(container_prefix);
                let list_continuation_indent =
                    if list_marker_test_regex().is_match(&prefix_without_blockquotes) {
                        markdown_column_width(&prefix_without_blockquotes)
                    } else {
                        0
                    };
                return Some(OpeningFence {
                    line_start,
                    content_start: line_end + 1,
                    quote_depth,
                    list_continuation_indent,
                    fence_char: parsed.fence_char,
                    fence_len: parsed.fence_len,
                    info_has_backtick: parsed.info_has_backtick,
                });
            }
        }
        if !has_newline {
            break;
        }
        line_start = line_end + 1;
    }
    None
}

struct ClosingFence {
    match_index: usize,
    cursor_after_line: usize,
}

fn find_closing_fence(
    text: &str,
    from: usize,
    quote_depth: usize,
    list_continuation_indent: usize,
    fence_char: u8,
    fence_len: usize,
) -> Option<ClosingFence> {
    let bytes = text.as_bytes();
    let first_line_end = text
        .get(from..)
        .and_then(|rest| rest.find('\n'))
        .map(|offset| from + offset)
        .unwrap_or(bytes.len());
    if first_line_end >= bytes.len() {
        return None;
    }
    let mut line_start = first_line_end + 1;
    while line_start < bytes.len() {
        let line_end = text[line_start..]
            .find('\n')
            .map(|offset| line_start + offset)
            .unwrap_or(bytes.len());
        let raw_line = &text[line_start..line_end];
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if is_closing_fence_line(
            line,
            quote_depth,
            list_continuation_indent,
            fence_char,
            fence_len,
        ) {
            return Some(ClosingFence {
                match_index: line_start - 1,
                cursor_after_line: line_end,
            });
        }
        if line_end >= bytes.len() {
            break;
        }
        line_start = line_end + 1;
    }
    None
}

fn is_closing_fence_line(
    line: &str,
    quote_depth: usize,
    list_continuation_indent: usize,
    fence_char: u8,
    fence_len: usize,
) -> bool {
    let Some(remaining) = strip_quote_prefix(line, quote_depth) else {
        return false;
    };
    let bytes = remaining.as_bytes();
    let mut position = 0usize;
    while position < bytes.len() && matches!(bytes[position], b' ' | b'\t') {
        position += 1;
    }
    let indent = markdown_column_width(&remaining[..position]);
    if indent < list_continuation_indent || indent > list_continuation_indent + 3 {
        return false;
    }
    let run_start = position;
    while position < bytes.len() && bytes[position] == fence_char {
        position += 1;
    }
    if position - run_start < fence_len {
        return false;
    }
    while position < bytes.len() && matches!(bytes[position], b' ' | b'\t') {
        position += 1;
    }
    position == bytes.len()
}

fn strip_quote_prefix(line: &str, depth: usize) -> Option<&str> {
    if depth == 0 {
        return Some(line);
    }
    let bytes = line.as_bytes();
    let mut position = 0usize;
    for _ in 0..depth {
        let mut spaces = 0usize;
        while position < bytes.len()
            && spaces < 3
            && matches!(bytes[position], b' ' | b'\t')
        {
            position += 1;
            spaces += 1;
        }
        if position >= bytes.len() || bytes[position] != b'>' {
            return None;
        }
        position += 1;
        if position < bytes.len() && matches!(bytes[position], b' ' | b'\t') {
            position += 1;
        }
    }
    Some(&line[position..])
}

fn strip_blockquote_markers(prefix: &str) -> String {
    let bytes = prefix.as_bytes();
    let mut out = String::new();
    let mut position = 0usize;
    while position < bytes.len() {
        let mut candidate = position;
        let mut spaces = 0usize;
        while candidate < bytes.len()
            && spaces < 3
            && matches!(bytes[candidate], b' ' | b'\t')
        {
            candidate += 1;
            spaces += 1;
        }
        if candidate < bytes.len() && bytes[candidate] == b'>' {
            candidate += 1;
            if candidate < bytes.len() && matches!(bytes[candidate], b' ' | b'\t') {
                candidate += 1;
            }
            position = candidate;
            continue;
        }
        let ch = prefix[position..].chars().next().unwrap();
        out.push(ch);
        position += ch.len_utf8();
    }
    out
}

fn markdown_column_width(value: &str) -> usize {
    let mut columns = 0usize;
    for character in value.chars() {
        columns = if character == '\t' {
            columns + (4 - (columns % 4))
        } else {
            columns + 1
        };
    }
    columns
}

fn find_markdown_container_boundary(
    text: &str,
    content_start: usize,
    quote_depth: usize,
    list_continuation_indent: usize,
) -> Option<usize> {
    if quote_depth == 0 && list_continuation_indent == 0 {
        return None;
    }
    let bytes = text.as_bytes();
    let mut line_start = content_start;
    while line_start < bytes.len() {
        let line_end = text[line_start..]
            .find('\n')
            .map(|offset| line_start + offset)
            .unwrap_or(bytes.len());
        let raw_line = &text[line_start..line_end];
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let content = if quote_depth > 0 {
            match strip_quote_prefix(line, quote_depth) {
                Some(rest) => rest,
                None => return Some(line_start),
            }
        } else {
            line
        };
        if list_continuation_indent > 0 && !content.trim().is_empty() {
            let whitespace_end = content
                .bytes()
                .take_while(|b| matches!(b, b' ' | b'\t'))
                .count();
            if markdown_column_width(&content[..whitespace_end]) < list_continuation_indent {
                return Some(line_start);
            }
        }
        if line_end >= bytes.len() {
            break;
        }
        line_start = line_end + 1;
    }
    None
}

fn strip_quote_prefix_lines(content: &str, quote_depth: usize) -> String {
    if quote_depth == 0 {
        return content.to_string();
    }
    let bytes = content.as_bytes();
    let mut out = String::with_capacity(content.len());
    let mut line_start = 0usize;
    loop {
        let line_end = content[line_start..]
            .find('\n')
            .map(|offset| line_start + offset)
            .unwrap_or(bytes.len());
        let raw_line = &content[line_start..line_end];
        out.push_str(strip_quote_prefix(raw_line, quote_depth).unwrap_or(raw_line));
        if line_end < bytes.len() {
            out.push('\n');
            line_start = line_end + 1;
        } else {
            break;
        }
    }
    out
}

fn protect_markdown_fenced_blocks(text: &str, protection: &mut CodeProtection) -> String {
    let mut result = String::new();
    let mut cursor = 0usize;
    let mut search_from = 0usize;
    loop {
        let Some(opening) = find_opening_fence(text, search_from) else {
            break;
        };
        if opening.info_has_backtick {
            search_from = opening.content_start;
            continue;
        }
        let boundary = find_markdown_container_boundary(
            text,
            opening.content_start,
            opening.quote_depth,
            opening.list_continuation_indent,
        );
        let closing = find_closing_fence(
            text,
            opening.content_start,
            opening.quote_depth,
            opening.list_continuation_indent,
            opening.fence_char,
            opening.fence_len,
        );
        let boundary_precedes_closing = boundary.is_some()
            && (closing.is_none() || boundary.unwrap() < closing.as_ref().unwrap().match_index);
        let effective_closing = if boundary_precedes_closing {
            None
        } else {
            closing
        };
        let content_end = if boundary_precedes_closing {
            boundary.unwrap()
        } else if let Some(closing) = &effective_closing {
            closing.match_index
        } else {
            text.len()
        };
        let content = strip_quote_prefix_lines(
            &text[opening.content_start..content_end],
            opening.quote_depth,
        );
        result.push_str(&text[cursor..opening.line_start]);
        result.push_str(&protection.protect(&content));
        if let Some(closing) = effective_closing {
            cursor = closing.cursor_after_line;
            search_from = cursor;
        } else {
            cursor = content_end;
            if boundary.is_none() {
                break;
            }
            search_from = cursor;
        }
    }
    result.push_str(&text[cursor..]);
    result
}

fn is_markdown_ascii_punctuation(byte: u8) -> bool {
    matches!(
        byte,
        b'!' | b'"'
            | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'\''
            | b'('
            | b')'
            | b'*'
            | b'+'
            | b','
            | b'-'
            | b'.'
            | b'/'
            | b':'
            | b';'
            | b'<'
            | b'='
            | b'>'
            | b'?'
            | b'@'
            | b'['
            | b'\\'
            | b']'
            | b'^'
            | b'_'
            | b'`'
            | b'{'
            | b'|'
            | b'}'
            | b'~'
    )
}

fn protect_markdown_escapes(text: &str, protection: &mut CodeProtection) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut position = 0usize;
    while position < bytes.len() {
        if bytes[position] == b'\\'
            && position + 1 < bytes.len()
            && is_markdown_ascii_punctuation(bytes[position + 1])
        {
            out.push_str(&protection.protect(&text[position + 1..position + 2]));
            position += 2;
            continue;
        }
        let ch = text[position..].chars().next().unwrap();
        out.push(ch);
        position += ch.len_utf8();
    }
    out
}

struct BacktickRun {
    start: usize,
    end: usize,
    length: usize,
}

fn protect_markdown_inline_code(text: &str, protection: &mut CodeProtection) -> String {
    let bytes = text.as_bytes();
    let mut runs: Vec<BacktickRun> = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'`' {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && bytes[index] == b'`' {
            index += 1;
        }
        runs.push(BacktickRun {
            start,
            end: index,
            length: index - start,
        });
    }
    let mut next_matching: Vec<Option<usize>> = vec![None; runs.len()];
    let mut next_by_length: HashMap<usize, usize> = HashMap::new();
    for run_index in (0..runs.len()).rev() {
        let length = runs[run_index].length;
        next_matching[run_index] = next_by_length.get(&length).copied();
        next_by_length.insert(length, run_index);
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut run_index = 0usize;
    while run_index < runs.len() {
        let opening = &runs[run_index];
        let Some(closing_index) = next_matching[run_index] else {
            run_index += 1;
            continue;
        };
        let closing = &runs[closing_index];
        out.push_str(&text[cursor..opening.start]);
        out.push_str(&protection.protect(&text[opening.end..closing.start]));
        cursor = closing.end;
        run_index = closing_index + 1;
    }
    out.push_str(&text[cursor..]);
    out
}

fn normalize_markdown_reference_label(label: &str) -> String {
    label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn collect_markdown_reference_labels(text: &str) -> HashSet<String> {
    let mut labels = HashSet::new();
    for captures in reference_definition_regex().captures_iter(text) {
        if let Some(label) = captures.get(1) {
            labels.insert(normalize_markdown_reference_label(label.as_str()));
        }
    }
    labels
}

fn remove_markdown_reference_definitions(text: &str) -> String {
    reference_definition_regex()
        .replace_all(text, "")
        .into_owned()
}

fn build_matching_delimiters(
    text: &str,
    open: u8,
    close: u8,
) -> HashMap<usize, usize> {
    let bytes = text.as_bytes();
    let mut openings: Vec<usize> = Vec::new();
    let mut matches = HashMap::new();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            index += 1;
            if index < bytes.len() {
                let ch = text[index..].chars().next().unwrap();
                index += ch.len_utf8();
            }
            continue;
        }
        if bytes[index] == open {
            openings.push(index);
            index += 1;
            continue;
        }
        if bytes[index] == close {
            if let Some(opening) = openings.pop() {
                matches.insert(opening, index);
            }
            index += 1;
            continue;
        }
        let ch = text[index..].chars().next().unwrap();
        index += ch.len_utf8();
    }
    matches
}

fn copy_markdown_char(text: &str, index: usize, out: &mut String) -> usize {
    match text[index..].chars().next() {
        Some(ch) => {
            out.push(ch);
            index + ch.len_utf8()
        }
        None => index,
    }
}

fn strip_markdown_links(text: &str, reference_labels: &HashSet<String>) -> String {
    let label_matches = build_matching_delimiters(text, b'[', b']');
    let destination_matches = build_matching_delimiters(text, b'(', b')');
    let bytes = text.as_bytes();
    let mut result = String::with_capacity(text.len());
    let mut index = 0usize;
    while index < bytes.len() {
        let is_image =
            bytes[index] == b'!' && bytes.get(index + 1) == Some(&b'[');
        let label_open_index = if is_image { index + 1 } else { index };
        if bytes.get(label_open_index) != Some(&b'[') {
            index = copy_markdown_char(text, index, &mut result);
            continue;
        }
        let Some(&label_close_index) = label_matches.get(&label_open_index) else {
            index = copy_markdown_char(text, index, &mut result);
            continue;
        };
        let destination_open_index = label_close_index + 1;
        if bytes.get(destination_open_index) == Some(&b'(') {
            let Some(&destination_close_index) = destination_matches.get(&destination_open_index)
            else {
                index = copy_markdown_char(text, index, &mut result);
                continue;
            };
            if is_image {
                result.push(' ');
            } else {
                result.push_str(&text[label_open_index + 1..label_close_index]);
            }
            index = destination_close_index + 1;
            continue;
        }
        let label = &text[label_open_index + 1..label_close_index];
        if bytes.get(destination_open_index) == Some(&b'[') {
            let Some(&reference_close_index) = label_matches.get(&destination_open_index) else {
                index = copy_markdown_char(text, index, &mut result);
                continue;
            };
            let explicit_reference =
                &text[destination_open_index + 1..reference_close_index];
            let reference = if explicit_reference.is_empty() {
                label
            } else {
                explicit_reference
            };
            if !reference_labels.contains(&normalize_markdown_reference_label(reference)) {
                index = copy_markdown_char(text, index, &mut result);
                continue;
            }
            if is_image {
                result.push(' ');
            } else {
                result.push_str(label);
            }
            index = reference_close_index + 1;
            continue;
        }
        if !reference_labels.contains(&normalize_markdown_reference_label(label)) {
            index = copy_markdown_char(text, index, &mut result);
            continue;
        }
        if is_image {
            result.push(' ');
        } else {
            result.push_str(label);
        }
        index = label_close_index + 1;
    }
    result
}

fn find_styled_span_end(
    text: &str,
    bytes: &[u8],
    inner_start: usize,
    marker: char,
    marker_len: usize,
    require_boundary: bool,
) -> Option<(usize, usize)> {
    let first = text.get(inner_start..)?.chars().next()?;
    if first == '\n' || first == marker || first.is_whitespace() {
        return None;
    }
    let marker_byte = marker as u8;
    let mut position = inner_start + first.len_utf8();
    let mut last_char = first;
    loop {
        if position >= bytes.len() {
            return None;
        }
        let byte = bytes[position];
        if byte == b'\n' {
            return None;
        }
        if byte == marker_byte {
            if marker_len == 2 && bytes.get(position + 1) != Some(&marker_byte) {
                return None;
            }
            if last_char.is_whitespace() || last_char == marker {
                return None;
            }
            let close_end = position + marker_len;
            if require_boundary
                && let Some(next) = text.get(close_end..).and_then(|r| r.chars().next())
                && is_markdown_word_char(next)
            {
                return None;
            }
            return Some((position, close_end));
        }
        let ch = text[position..].chars().next().unwrap();
        last_char = ch;
        position += ch.len_utf8();
    }
}

fn replace_styled_spans(
    text: &str,
    marker: char,
    double: bool,
    require_boundary: bool,
) -> String {
    let marker_byte = marker as u8;
    let marker_len = if double { 2 } else { 1 };
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0usize;
    let mut previous: Option<char> = None;
    while index < bytes.len() {
        if bytes[index] == marker_byte {
            let boundary_ok = !require_boundary
                || previous.map_or(true, |ch| !is_markdown_word_char(ch));
            let opener_ok =
                !double || bytes.get(index + 1) == Some(&marker_byte);
            if boundary_ok && opener_ok {
                let inner_start = index + marker_len;
                if let Some((inner_end, close_end)) = find_styled_span_end(
                    text,
                    bytes,
                    inner_start,
                    marker,
                    marker_len,
                    require_boundary,
                ) {
                    out.push_str(&text[inner_start..inner_end]);
                    previous = Some(marker);
                    index = close_end;
                    continue;
                }
            }
        }
        let ch = text[index..].chars().next().unwrap();
        out.push(ch);
        previous = Some(ch);
        index += ch.len_utf8();
    }
    out
}

/// Provider notice ("Moved to background") that lists newly backgrounded tasks.
const BACKGROUND_TASKS_CHANGED_NATIVE_EVENT_TYPE: &str = "background_tasks_changed";

/// Tie-break rank for activities at the same sequence and timestamp: an end
/// sorts after a patch or notice, a start before both.
fn background_task_activity_lifecycle_rank(kind: &str) -> u8 {
    match kind {
        "task.started" => 0,
        "task.completed" => 2,
        _ => 1,
    }
}

/// True for activities that can change the outstanding background-task set:
/// a task status patch, a task's end, or a "Moved to background" notice.
fn is_background_task_activity(activity: &Value) -> bool {
    let kind = get(activity, "kind").as_str().unwrap_or_default();
    if kind == "task.updated" || kind == "task.completed" {
        return true;
    }
    kind == "runtime.warning"
        && get(activity, "payload")
            .get("nativeEventType")
            .and_then(Value::as_str)
            == Some(BACKGROUND_TASKS_CHANGED_NATIVE_EVENT_TYPE)
}

/// Mirrors the web client's activity order restricted to background-task kinds:
/// sequence-less rows first, then sequence, created_at, lifecycle rank and id.
fn compare_background_task_activities(left: &Value, right: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (
        get(left, "sequence").as_i64(),
        get(right, "sequence").as_i64(),
    ) {
        (Some(a), Some(b)) if a != b => return a.cmp(&b),
        (Some(_), None) => return Ordering::Greater,
        (None, Some(_)) => return Ordering::Less,
        _ => {}
    }
    let created = get(left, "createdAt")
        .as_str()
        .unwrap_or_default()
        .cmp(get(right, "createdAt").as_str().unwrap_or_default());
    if created != Ordering::Equal {
        return created;
    }
    let rank = background_task_activity_lifecycle_rank(
        get(left, "kind").as_str().unwrap_or_default(),
    )
    .cmp(&background_task_activity_lifecycle_rank(
        get(right, "kind").as_str().unwrap_or_default(),
    ));
    if rank != Ordering::Equal {
        return rank;
    }
    get(left, "id")
        .as_str()
        .unwrap_or_default()
        .cmp(get(right, "id").as_str().unwrap_or_default())
}

/// Background tasks still running anywhere in the thread, folded over the
/// already-ordered activities. Not scoped to the latest turn: subagents from an
/// earlier turn stay outstanding after a finished one wakes the agent.
fn fold_outstanding_background_task_ids(
    activities: &[&Value],
) -> std::collections::HashSet<String> {
    let mut outstanding = std::collections::HashSet::new();
    for activity in activities {
        let kind = get(activity, "kind").as_str().unwrap_or_default();
        let payload = get(activity, "payload");
        if kind == "runtime.warning" {
            if payload.get("nativeEventType").and_then(Value::as_str)
                != Some(BACKGROUND_TASKS_CHANGED_NATIVE_EVENT_TYPE)
            {
                continue;
            }
            let Some(tasks) = payload
                .get("data")
                .and_then(|data| data.get("tasks"))
                .and_then(Value::as_array)
            else {
                continue;
            };
            for task in tasks {
                if let Some(task_id) = get(task, "task_id").as_str() {
                    outstanding.insert(task_id.to_string());
                }
            }
            continue;
        }
        let Some(task_id) = payload.get("taskId").and_then(Value::as_str) else {
            continue;
        };
        if kind == "task.completed" {
            outstanding.remove(task_id);
        } else if kind == "task.updated" {
            let status = payload.get("status").and_then(Value::as_str);
            let stopped = matches!(status, Some("completed" | "failed" | "killed" | "paused"))
                || payload.get("isBackgrounded") == Some(&Value::Bool(false));
            if stopped {
                outstanding.remove(task_id);
            } else if payload.get("isBackgrounded") == Some(&Value::Bool(true)) {
                outstanding.insert(task_id.to_string());
            }
        }
    }
    outstanding
}

/// Outstanding background tasks for one thread's shell row. Only counted while
/// the session can still finish them (present and not stopped/errored); a
/// thread with no session reports 0 without reading its task history.
fn pending_background_task_count(activities: &[Value], session_status: Option<&str>) -> usize {
    if !matches!(session_status, Some(status) if status != "stopped" && status != "error") {
        return 0;
    }
    let mut rows: Vec<&Value> = activities
        .iter()
        .filter(|activity| is_background_task_activity(activity))
        .collect();
    rows.sort_by(|left, right| compare_background_task_activities(left, right));
    fold_outstanding_background_task_ids(&rows).len()
}

fn insert_nullable_fields(out: &mut Map<String, Value>, row: &Value, keys: &[&str]) {
    for key in keys {
        out.insert((*key).into(), nullable_field(row, key));
    }
}

/// Mirrors upstream `toProjectedThreadShellFromStoredSummary`: a fixed shell
/// field set built from the stored summary columns, without detail-only fields.
fn to_thread_shell(thread: &Value) -> Value {
    let Some(row) = thread.as_object() else {
        return thread.clone();
    };
    let activities = row
        .get("activities")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let session_status = row
        .get("session")
        .and_then(|session| session.get("status"))
        .and_then(Value::as_str);
    let pending_background_task_count = pending_background_task_count(activities, session_status);
    let row = Value::Object(row.clone());
    let row = &row;
    let mut shell = Map::new();
    insert_nullable_fields(
        &mut shell,
        row,
        &[
            "usageLimitRecoverySource",
            "usageLimitRecovery",
            "usageLimitRecoveryCancelledAt",
            "usageLimitRecoveryCancelledTurnId",
            "usageLimitRecoveryLastResetAt",
        ],
    );
    if bool_field(row, "isProjectImport") {
        shell.insert("isProjectImport".into(), json!(true));
    }
    if let Some(review) = non_null_field(row, "claudeCacheReview") {
        shell.insert("claudeCacheReview".into(), review.clone());
    }
    for key in [
        "id",
        "projectId",
        "title",
        "modelSelection",
        "runtimeMode",
        "interactionMode",
        "envMode",
    ] {
        shell.insert(key.into(), nullable_field(row, key));
    }
    insert_nullable_fields(
        &mut shell,
        row,
        &[
            "branch",
            "worktreePath",
            "workingDirectory",
            "associatedWorktreePath",
            "associatedWorktreeBranch",
            "associatedWorktreeRef",
        ],
    );
    shell.insert(
        "createBranchFlowCompleted".into(),
        json!(bool_field(row, "createBranchFlowCompleted")),
    );
    shell.insert("isPinned".into(), json!(bool_field(row, "isPinned")));
    insert_nullable_fields(
        &mut shell,
        row,
        &[
            "parentThreadId",
            "creationSource",
            "sourceThreadId",
            "sourceTurnId",
            "gatewayOperationId",
            "gatewayOperationIndex",
            "subagentAgentId",
            "subagentNickname",
            "subagentRole",
            "forkSourceThreadId",
        ],
    );
    if let Some(message_id) = row
        .get("forkSourceMessageId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        shell.insert("forkSourceMessageId".into(), json!(message_id));
    }
    insert_nullable_fields(
        &mut shell,
        row,
        &[
            "sidechatSourceThreadId",
            "sidechatContext",
            "sidechatLastActivityAt",
            "sidechatExpiredAt",
            "lastKnownPr",
        ],
    );
    shell.insert(
        "pullRequests".into(),
        row.get("pullRequests")
            .cloned()
            .unwrap_or_else(|| json!([])),
    );
    shell.insert("latestTurn".into(), nullable_field(row, "latestTurn"));
    shell.insert(
        "latestUserMessageAt".into(),
        nullable_field(row, "latestUserMessageAt"),
    );
    shell.insert(
        "latestHumanMessageAt".into(),
        nullable_field(row, "latestHumanMessageAt"),
    );
    shell.insert(
        "hasPendingApprovals".into(),
        json!(bool_field(row, "hasPendingApprovals")),
    );
    shell.insert(
        "hasPendingUserInput".into(),
        json!(bool_field(row, "hasPendingUserInput")),
    );
    shell.insert(
        "hasActionableProposedPlan".into(),
        json!(bool_field(row, "hasActionableProposedPlan")),
    );
    shell.insert(
        "goal".into(),
        row.get("goal")
            .and_then(Value::as_str)
            .map(|goal| json!(goal))
            .unwrap_or_else(|| json!("")),
    );
    insert_nullable_fields(
        &mut shell,
        row,
        &[
            "goalStartedAt",
            "goalPausedAt",
            "createdAt",
            "updatedAt",
            "archivedAt",
            "settledAt",
            "snoozedUntil",
            "snoozeReminderAt",
            "handoff",
            "session",
        ],
    );
    shell.insert(
        "pendingBackgroundTaskCount".into(),
        json!(pending_background_task_count),
    );
    if let Some(preview) = row
        .get("latestReplyPreview")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        shell.insert("latestReplyPreview".into(), json!(preview));
    }
    Value::Object(shell)
}

/// Mirrors upstream `toProjectedThread`: the full read model and thread detail
/// share the same fixed field projection.
fn to_projected_thread(thread: &Value, include_checkpoint_started_at: bool) -> Value {
    let row = thread;
    let mut out = Map::new();
    insert_nullable_fields(
        &mut out,
        row,
        &[
            "usageLimitRecoverySource",
            "usageLimitRecovery",
            "usageLimitRecoveryCancelledAt",
            "usageLimitRecoveryCancelledTurnId",
            "usageLimitRecoveryLastResetAt",
        ],
    );
    if bool_field(row, "isProjectImport") {
        out.insert("isProjectImport".into(), json!(true));
    }
    if let Some(review) = non_null_field(row, "claudeCacheReview") {
        out.insert("claudeCacheReview".into(), review.clone());
    }
    for key in [
        "id",
        "projectId",
        "title",
        "modelSelection",
        "runtimeMode",
        "interactionMode",
        "envMode",
    ] {
        out.insert(key.into(), nullable_field(row, key));
    }
    insert_nullable_fields(
        &mut out,
        row,
        &[
            "branch",
            "worktreePath",
            "workingDirectory",
            "associatedWorktreePath",
            "associatedWorktreeBranch",
            "associatedWorktreeRef",
        ],
    );
    out.insert(
        "createBranchFlowCompleted".into(),
        json!(bool_field(row, "createBranchFlowCompleted")),
    );
    out.insert("isPinned".into(), json!(bool_field(row, "isPinned")));
    insert_nullable_fields(
        &mut out,
        row,
        &[
            "parentThreadId",
            "creationSource",
            "sourceThreadId",
            "sourceTurnId",
            "gatewayOperationId",
            "gatewayOperationIndex",
            "subagentAgentId",
            "subagentNickname",
            "subagentRole",
            "forkSourceThreadId",
        ],
    );
    if let Some(message_id) = row
        .get("forkSourceMessageId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        out.insert("forkSourceMessageId".into(), json!(message_id));
    }
    insert_nullable_fields(
        &mut out,
        row,
        &[
            "sidechatSourceThreadId",
            "sidechatContext",
            "sidechatLastActivityAt",
            "sidechatExpiredAt",
            "lastKnownPr",
        ],
    );
    out.insert(
        "pullRequests".into(),
        row.get("pullRequests")
            .cloned()
            .unwrap_or_else(|| json!([])),
    );
    out.insert("latestTurn".into(), nullable_field(row, "latestTurn"));
    out.insert(
        "latestUserMessageAt".into(),
        nullable_field(row, "latestUserMessageAt"),
    );
    out.insert(
        "latestHumanMessageAt".into(),
        nullable_field(row, "latestHumanMessageAt"),
    );
    out.insert(
        "hasPendingApprovals".into(),
        json!(bool_field(row, "hasPendingApprovals")),
    );
    out.insert(
        "hasPendingUserInput".into(),
        json!(bool_field(row, "hasPendingUserInput")),
    );
    out.insert(
        "hasActionableProposedPlan".into(),
        json!(bool_field(row, "hasActionableProposedPlan")),
    );
    insert_nullable_fields(
        &mut out,
        row,
        &[
            "createdAt",
            "updatedAt",
            "archivedAt",
            "settledAt",
            "snoozedUntil",
            "snoozeReminderAt",
            "deletedAt",
            "handoff",
        ],
    );
    for key in [
        "pinnedMessages",
        "notes",
        "goal",
        "goalStartedAt",
        "goalPausedAt",
        "goalAchievements",
    ] {
        if let Some(value) = non_null_field(row, key) {
            out.insert(key.into(), value.clone());
        }
    }
    for key in ["messages", "proposedPlans", "activities", "pendingInteractions"] {
        out.insert(
            key.into(),
            row.get(key).cloned().unwrap_or_else(|| json!([])),
        );
    }
    let checkpoints = row
        .get("checkpoints")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .map(|checkpoint| {
                    let mut checkpoint = checkpoint.clone();
                    if !include_checkpoint_started_at
                        && let Some(obj) = checkpoint.as_object_mut()
                    {
                        obj.remove("startedAt");
                    }
                    checkpoint
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    out.insert("checkpoints".into(), json!(checkpoints));
    out.insert("session".into(), nullable_field(row, "session"));
    Value::Object(out)
}

fn live_rows(rows: Option<&Value>) -> Vec<Value> {
    rows.and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|row| get(row, "deletedAt").is_null())
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// True when the raw (deletion-inclusive) row set contains any live row,
/// mirroring the upstream `deletedAt === null` filters before projection.
fn has_live_row(rows: Option<&Value>) -> bool {
    rows.and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(|row| get(row, "deletedAt").is_null()))
}

/// A durable `project.created` with no later `project.deleted` on the same
/// stream means an empty shell lost a project the event journal still owns.
fn empty_project_shell_repair_required(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT EXISTS ( \
           SELECT 1 FROM orchestration_events AS created \
           WHERE created.aggregate_kind = 'project' \
             AND created.event_type = 'project.created' \
             AND NOT EXISTS ( \
               SELECT 1 FROM orchestration_events AS deleted \
               WHERE deleted.aggregate_kind = 'project' \
                 AND deleted.stream_id = created.stream_id \
                 AND deleted.event_type = 'project.deleted' \
                 AND deleted.sequence > created.sequence \
             ) \
         )",
        [],
        |row| row.get::<_, i64>(0),
    )
    .map(|exists| exists != 0)
    .unwrap_or(false)
}

/// Any thread event at all, deletions included: once thread history exists in
/// the journal, an empty thread projection can only be proven by a projector
/// catch-up, so the shell stays unverified.
fn thread_event_exists(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM orchestration_events WHERE aggregate_kind = 'thread')",
        [],
        |row| row.get::<_, i64>(0),
    )
    .map(|exists| exists != 0)
    .unwrap_or(true)
}

/// Shell repair/verification flags. `requiresEmptyProjectShellRepair` is only
/// meaningful while nothing live remains; the empty-thread proof is requested
/// by the queried snapshot only and is conservative about unapplied history.
fn shell_flags(
    snap: &Value,
    conn: &Connection,
    verify_empty_threads: bool,
) -> (bool, Option<bool>) {
    let has_live_projects = has_live_row(snap.get("projects"));
    let has_live_threads = has_live_row(snap.get("threads"));
    let requires_empty_project_shell_repair =
        !has_live_projects && !has_live_threads && empty_project_shell_repair_required(conn);
    let empty_thread_shell_verified = verify_empty_threads.then(|| {
        !has_live_threads
            && !requires_empty_project_shell_repair
            && !thread_event_exists(conn)
    });
    (requires_empty_project_shell_repair, empty_thread_shell_verified)
}

fn shell_snapshot_from_read_model(
    snap: &Value,
    providers: Vec<Value>,
    requires_empty_project_shell_repair: bool,
    empty_thread_shell_verified: Option<bool>,
) -> Value {
    let strip_deleted_at = |mut row: Value| {
        if let Some(obj) = row.as_object_mut() {
            obj.remove("deletedAt");
        }
        row
    };
    let spaces = live_rows(snap.get("spaces"))
        .into_iter()
        .map(strip_deleted_at)
        .collect::<Vec<_>>();
    let projects = live_rows(snap.get("projects"))
        .into_iter()
        .map(strip_deleted_at)
        .collect::<Vec<_>>();
    let live_threads = live_rows(snap.get("threads"));
    let has_messages = live_threads.iter().any(|thread| {
        thread["messages"].as_array().is_some_and(|messages| !messages.is_empty())
    });
    let threads = live_threads.iter()
        .map(to_thread_shell)
        .collect::<Vec<_>>();
    let mut shell = json!({
        "snapshotSequence": snap.get("snapshotSequence"),
        "hasThreadMessages": has_messages,
        "requiresEmptyProjectShellRepair": requires_empty_project_shell_repair,
        "spaces": spaces,
        "projects": projects,
        "threads": threads,
        "updatedAt": snap.get("updatedAt"),
        "providers": providers,
    });
    if let Some(verified) = empty_thread_shell_verified {
        if let Some(obj) = shell.as_object_mut() {
            obj.insert("emptyThreadShellVerified".into(), json!(verified));
        }
    }
    shell
}

/// Build the shell snapshot from a read model. The queried RPC snapshot proves
/// an empty thread shell; subscription snapshots omit that proof to match the
/// upstream `getShellSnapshot()` call without `verifyEmptyThreads`.
fn build_shell_snapshot(conn: &Connection, verify_empty_threads: bool) -> Result<Value, WsErr> {
    let snap = read_model(conn)?;
    let (requires_empty_project_shell_repair, empty_thread_shell_verified) =
        shell_flags(&snap, conn, verify_empty_threads);
    // The shell projection excludes the heavy row families, so its fence comes
    // from the base rows plus latest turns and sessions only.
    let history_updated_at = turn_history_updated_at(conn);
    let updated_at = shell_updated_at(
        &snap,
        projection_state_updated_at(conn).as_deref(),
        history_updated_at.as_deref(),
    );
    let mut shell = shell_snapshot_from_read_model(
        &snap,
        crate::provider_cache::provider_statuses(),
        requires_empty_project_shell_repair,
        empty_thread_shell_verified,
    );
    if let Some(obj) = shell.as_object_mut() {
        obj.insert("updatedAt".into(), json!(updated_at));
    }
    Ok(shell)
}

pub fn get_shell_snapshot() -> Result<Value, WsErr> {
    let Some(copy) = open_state_copy() else {
        return Err(err("state.sqlite is unavailable"));
    };
    build_shell_snapshot(&copy.conn, true)
}

fn thread_detail_snapshot(conn: &Connection, thread_id: &str) -> Result<Value, WsErr> {
    for thread in load_threads_filtered(conn, true, Some(thread_id)) {
        if get(&thread, "deletedAt").is_null() && get(&thread, "id").as_str() == Some(thread_id) {
            let sequence = snapshot_sequence(conn)?;
            let mut thread = thread;
            apply_derived_thread_summary(&mut thread);
            let thread = to_projected_thread(&thread, true);
            let history_revision = history_revision_sequence(conn, thread_id, sequence);
            return Ok(json!({
                "snapshotSequence": sequence,
                "thread": thread,
                "historyRevisionSequence": history_revision,
            }));
        }
    }
    Ok(Value::Null)
}

pub fn get_thread_detail_snapshot(payload: &Value) -> Result<Value, WsErr> {
    let thread_id = payload
        .get("threadId")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if thread_id.is_empty() {
        return Err(err("threadId is required"));
    }
    with_state_reader(|conn| thread_detail_snapshot(conn, &thread_id))
        .ok_or_else(|| err("state.sqlite is unavailable"))?
}

const SEARCH_MAX_EXCERPT: usize = 320;

/// `orchestration.searchThreads`: message-content search over persisted history.
/// Returns one match row per thread: first-hit excerpt and count of matching messages.
pub fn search_threads(payload: &Value) -> Result<Value, WsErr> {
    let query = payload
        .get("query")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    if query.chars().count() < 2 || query.chars().count() > 200 {
        return Err(err("query must be 2-200 characters"));
    }
    let limit = payload
        .get("limit")
        .and_then(|v| v.as_i64())
        .unwrap_or(20)
        .clamp(1, 50) as usize;
    let Some(copy) = open_state_copy() else {
        return Err(err("state.sqlite is unavailable"));
    };
    let conn = &copy.conn;
    let escaped = query.replace('%', "\\%").replace('_', "\\_");
    let mut stmt = conn
        .prepare(
            "SELECT thread_id, text FROM projection_thread_messages \
             WHERE text LIKE ?1 ESCAPE '\\' ORDER BY created_at",
        )
        .map_err(|e| err(e.to_string()))?;
    let needle = format!("%{escaped}%");
    let rows = stmt
        .query_map([needle.as_str()], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| err(e.to_string()))?;
    let mut by_thread: std::collections::BTreeMap<String, (String, i64)> =
        std::collections::BTreeMap::new();
    for row in rows.flatten() {
        let (tid, text) = row;
        let entry = by_thread.entry(tid).or_insert_with(|| (text.clone(), 0));
        entry.1 += 1;
        if entry.0.len() > text.len() {
            // Keep the earliest matching message's text for the excerpt.
            entry.0 = text;
        }
    }
    let mut matches = Vec::new();
    for (tid, (text, count)) in by_thread.into_iter().take(limit) {
        let lower_q = query.to_lowercase();
        let excerpt: String = if let Some(pos) = text.to_lowercase().find(&lower_q) {
            let char_pos = text[..pos].chars().count();
            let start = char_pos.saturating_sub(80);
            let end = (char_pos + lower_q.chars().count() + 240).min(text.chars().count());
            let mut s: String = text.chars().skip(start).take(end - start).collect();
            if start > 0 {
                s = format!("â€¦{s}");
            }
            if end < text.chars().count() {
                s = format!("{s}â€¦");
            }
            s.chars().take(SEARCH_MAX_EXCERPT).collect()
        } else {
            text.chars().take(SEARCH_MAX_EXCERPT).collect()
        };
        matches.push(json!({
            "threadId": tid,
            "excerpt": excerpt,
            "matchCount": count,
        }));
    }
    Ok(json!({ "matches": matches }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn messages_fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_thread_messages (
                message_id TEXT,
                thread_id TEXT,
                turn_id TEXT,
                role TEXT,
                text TEXT,
                is_streaming INTEGER,
                created_at TEXT,
                updated_at TEXT,
                attachments_json TEXT,
                source TEXT,
                skills_json TEXT,
                mentions_json TEXT,
                dispatch_mode TEXT,
                dispatch_origin TEXT,
                sequence INTEGER,
                text_event_sequence INTEGER,
                text_json TEXT,
                starts_new_turn INTEGER,
                async_user_input_json TEXT
            );",
        )
        .unwrap();
        conn
    }

    fn insert_message(
        conn: &Connection,
        thread_id: &str,
        message_id: &str,
        created_at: &str,
        sequence: Option<i64>,
    ) {
        conn.execute(
            "INSERT INTO projection_thread_messages \
             (message_id, thread_id, role, text, created_at, sequence) \
             VALUES (?1, ?2, 'user', ?1, ?3, ?4)",
            rusqlite::params![message_id, thread_id, created_at, sequence],
        )
        .unwrap();
    }

    #[test]
    fn thread_messages_window_keeps_newest_2000_in_ascending_order() {
        let conn = messages_fixture();
        for index in 0..2_005 {
            let created_at = format!("2026-02-24T00:{:02}:{:02}.000Z", index / 60, index % 60);
            insert_message(
                &conn,
                "thread-1",
                &format!("message-{index:04}"),
                &created_at,
                None,
            );
        }
        insert_message(&conn, "thread-2", "other-thread-message", "2026-03-01T00:00:00.000Z", None);

        let messages = load_thread_messages(&conn, "thread-1", true);
        assert_eq!(messages.len(), 2_000);
        let ids: Vec<&str> = messages
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str))
            .collect();
        assert_eq!(ids.first().copied(), Some("message-0005"));
        assert_eq!(ids.last().copied(), Some("message-2004"));
    }

    #[test]
    fn thread_messages_window_ranks_by_sequence_and_drops_null_sequence_last() {
        let conn = messages_fixture();
        for index in 0..2_005 {
            let created_at = format!("2026-02-24T00:{:02}:{:02}.000Z", index / 60, index % 60);
            let sequence = 2_004 - index;
            insert_message(
                &conn,
                "thread-1",
                &format!("message-{index:04}"),
                &created_at,
                Some(sequence),
            );
        }
        for index in 0..3 {
            insert_message(
                &conn,
                "thread-1",
                &format!("null-sequence-{index}"),
                &format!("2026-12-31T00:00:0{index}.000Z"),
                None,
            );
        }

        let messages = load_thread_messages(&conn, "thread-1", true);
        assert_eq!(messages.len(), 2_000);
        let ids: Vec<&str> = messages
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str))
            .collect();
        assert_eq!(ids.first().copied(), Some("message-1999"));
        assert_eq!(ids.last().copied(), Some("message-0000"));
        assert!(ids.iter().all(|id| !id.starts_with("null-sequence-")));
    }

    #[test]
    fn latest_turn_uses_newest_bound_turn_and_contract_state() {
        let turns = vec![
            json!({
                "turnId": null,
                "state": "pending",
                "requestedAt": "2026-03-01T00:00:00.000Z"
            }),
            json!({
                "turnId": "turn-b",
                "state": "pending",
                "requestedAt": "2026-02-01T00:00:00.000Z",
                "startedAt": null,
                "completedAt": null,
                "assistantMessageId": null,
                "pendingMessageId": "message-b",
                "checkpointTurnCount": 2
            }),
            json!({
                "turnId": "turn-a",
                "state": "completed",
                "requestedAt": "2026-01-01T00:00:00.000Z",
                "startedAt": "2026-01-01T00:00:01.000Z",
                "completedAt": "2026-01-01T00:00:02.000Z",
                "assistantMessageId": "message-a"
            }),
        ];

        let latest = select_latest_turn(&turns);
        assert_eq!(latest.get("turnId").and_then(Value::as_str), Some("turn-b"));
        assert_eq!(latest.get("state").and_then(Value::as_str), Some("running"));
        assert!(latest.get("pendingMessageId").is_none());
        assert!(latest.get("checkpointTurnCount").is_none());

        for (persisted, expected) in [
            ("error", "error"),
            ("interrupted", "interrupted"),
            ("completed", "completed"),
            ("queued", "running"),
        ] {
            let projected = project_latest_turn(&json!({
                "turnId": "turn",
                "state": persisted,
                "requestedAt": "2026-01-01T00:00:00.000Z",
                "startedAt": null,
                "completedAt": null,
                "assistantMessageId": null
            }));
            assert_eq!(
                projected.get("state").and_then(Value::as_str),
                Some(expected)
            );
        }
    }

    #[test]
    fn checkpoints_follow_completed_live_and_fallback_rules() {
        let turns = vec![
            json!({
                "turnId": "t2",
                "checkpointTurnCount": 2,
                "checkpointRef": "ref-2",
                "checkpointStatus": "ready",
                "checkpointFiles": [{"path": "b.ts"}],
                "assistantMessageId": null,
                "startedAt": "2026-01-01T00:00:02.000Z",
                "completedAt": "2026-01-01T00:00:03.000Z",
                "requestedAt": "2026-01-01T00:00:01.000Z"
            }),
            json!({
                "turnId": "t3",
                "checkpointTurnCount": 3,
                "checkpointRef": "provider-diff:live",
                "checkpointStatus": "missing",
                "checkpointFiles": [],
                "assistantMessageId": "m3",
                "startedAt": null,
                "completedAt": null,
                "requestedAt": "2026-01-01T00:00:04.000Z"
            }),
            json!({
                "turnId": "t1",
                "checkpointTurnCount": 1,
                "checkpointRef": "ref-1",
                "checkpointStatus": "ready",
                "checkpointFiles": [],
                "assistantMessageId": null,
                "startedAt": null,
                "completedAt": "2026-01-01T00:00:00.000Z",
                "requestedAt": "2026-01-01T00:00:00.000Z"
            }),
            json!({
                "turnId": "t4",
                "checkpointTurnCount": 4,
                "checkpointRef": "provider-diff:other",
                "checkpointStatus": "ready",
                "checkpointFiles": [],
                "assistantMessageId": null,
                "startedAt": null,
                "completedAt": null,
                "requestedAt": "2026-01-01T00:00:05.000Z"
            }),
            json!({
                "turnId": "t5",
                "checkpointTurnCount": null,
                "checkpointRef": null,
                "checkpointStatus": "missing",
                "checkpointFiles": [],
                "assistantMessageId": null,
                "startedAt": null,
                "completedAt": null,
                "requestedAt": "2026-01-01T00:00:06.000Z"
            }),
        ];

        let checkpoints = load_checkpoints(&turns);
        let ids: Vec<&str> = checkpoints
            .iter()
            .filter_map(|checkpoint| checkpoint.get("turnId").and_then(Value::as_str))
            .collect();
        assert_eq!(ids, vec!["t1", "t2", "t3"]);

        assert!(checkpoints[0].get("startedAt").is_none());
        assert_eq!(
            checkpoints[1].get("startedAt").and_then(Value::as_str),
            Some("2026-01-01T00:00:02.000Z")
        );
        assert_eq!(
            checkpoints[2].get("completedAt").and_then(Value::as_str),
            Some("2026-01-01T00:00:04.000Z")
        );
    }

    #[test]
    fn pending_interactions_exclude_confirmed_include_thread_and_order() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_pending_interactions (
                interaction_kind TEXT,
                request_id TEXT,
                thread_id TEXT,
                turn_id TEXT,
                lifecycle_generation TEXT,
                status TEXT,
                decision TEXT,
                response_command_id TEXT,
                response_requested_at TEXT,
                created_at TEXT,
                resolved_at TEXT
            );",
        )
        .unwrap();
        let insert = |kind: &str, request: &str, thread: &str, status: &str, created: &str| {
            conn.execute(
                "INSERT INTO projection_pending_interactions \
                 (interaction_kind, request_id, thread_id, status, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![kind, request, thread, status, created],
            )
            .unwrap();
        };
        insert(
            "approval",
            "z",
            "thread-1",
            "confirmed",
            "2026-01-01T00:00:02.000Z",
        );
        insert(
            "approval",
            "b",
            "thread-1",
            "pending",
            "2026-01-01T00:00:02.000Z",
        );
        insert(
            "approval",
            "a",
            "thread-1",
            "pending",
            "2026-01-01T00:00:02.000Z",
        );
        insert(
            "userInput",
            "c",
            "thread-1",
            "retryable",
            "2026-01-01T00:00:01.000Z",
        );
        insert(
            "approval",
            "other",
            "thread-2",
            "pending",
            "2026-01-01T00:00:00.000Z",
        );

        let rows = load_pending_interactions(&conn, "thread-1");
        let requests: Vec<&str> = rows
            .iter()
            .filter_map(|row| row.get("requestId").and_then(Value::as_str))
            .collect();
        assert_eq!(requests, vec!["c", "a", "b"]);
        assert!(rows.iter().all(|row| {
            row.get("threadId").and_then(Value::as_str) == Some("thread-1")
                && row.get("status").and_then(Value::as_str) != Some("confirmed")
        }));
    }

    #[test]
    fn history_revision_sequence_respects_thread_type_and_fence() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE orchestration_events (
                sequence INTEGER PRIMARY KEY,
                aggregate_kind TEXT,
                stream_id TEXT,
                event_type TEXT
            );",
        )
        .unwrap();
        let insert = |sequence: i64, kind: &str, stream: &str, event_type: &str| {
            conn.execute(
                "INSERT INTO orchestration_events \
                 (sequence, aggregate_kind, stream_id, event_type) \
                 VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![sequence, kind, stream, event_type],
            )
            .unwrap();
        };
        insert(1, "thread", "thread-1", "thread.reverted");
        insert(2, "project", "thread-1", "thread.reverted");
        insert(3, "thread", "thread-1", "thread.conversation-rolled-back");
        insert(4, "thread", "thread-2", "thread.reverted");
        insert(5, "thread", "thread-1", "thread.message-sent");
        insert(8, "thread", "thread-1", "thread.reverted");

        assert_eq!(history_revision_sequence(&conn, "thread-1", 7), 3);
        assert_eq!(history_revision_sequence(&conn, "thread-1", 8), 8);
        assert_eq!(history_revision_sequence(&conn, "thread-1", 0), 0);
        assert_eq!(history_revision_sequence(&conn, "missing", 8), 0);
    }

    fn message_fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_thread_messages (
                message_id TEXT, thread_id TEXT, turn_id TEXT, role TEXT, text TEXT,
                is_streaming INTEGER, created_at TEXT, updated_at TEXT,
                attachments_json TEXT, source TEXT, skills_json TEXT, mentions_json TEXT,
                dispatch_mode TEXT, dispatch_origin TEXT, sequence INTEGER,
                starts_new_turn INTEGER, async_user_input_json TEXT, text_json TEXT
            );
            CREATE TABLE message_text_chunks (
                thread_id TEXT, message_id TEXT, event_sequence INTEGER,
                segment_sequence INTEGER, text_json TEXT, updated_at TEXT
            );
            CREATE TABLE message_text_segments (
                thread_id TEXT, message_id TEXT, sequence INTEGER,
                started_at TEXT, ended_at TEXT, text TEXT, text_json TEXT
            );",
        )
        .unwrap();
        conn
    }

    #[test]
    fn messages_project_encoded_text_chunks_and_text_segments() {
        let conn = message_fixture();
        conn.execute(
            "INSERT INTO projection_thread_messages \
             (message_id, thread_id, turn_id, role, text, is_streaming, created_at, \
              updated_at, source, sequence, starts_new_turn, text_json) \
             VALUES ('m-encoded', 'thread-1', NULL, 'user', '', 0, \
              '2026-01-01T00:00:01.000Z', '2026-01-01T00:00:01.000Z', 'native', 1, 1, ?1)",
            rusqlite::params![r#""encoded\u0000body""#],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_thread_messages \
             (message_id, thread_id, turn_id, role, text, is_streaming, created_at, \
              updated_at, source, sequence, starts_new_turn, text_json) \
             VALUES ('m-stream', 'thread-1', NULL, 'assistant', '', 1, \
              '2026-01-01T00:00:02.000Z', '2026-01-01T00:00:02.000Z', 'native', 5, NULL, NULL)",
            [],
        )
        .unwrap();
        let insert_chunk = |event_sequence: i64, segment_sequence: Option<i64>, text_json: &str, updated_at: &str| {
            conn.execute(
                "INSERT INTO message_text_chunks \
                 (thread_id, message_id, event_sequence, segment_sequence, text_json, updated_at) \
                 VALUES ('thread-1', 'm-stream', ?1, ?2, ?3, ?4)",
                rusqlite::params![event_sequence, segment_sequence, text_json, updated_at],
            )
            .unwrap();
        };
        // A repeated boundary detaches the earlier chunk from its segment, but
        // it still contributes to the complete message body.
        insert_chunk(4, None, r#""old""#, "2026-01-01T00:00:04.000Z");
        insert_chunk(6, Some(5), r#""Hel""#, "2026-01-01T00:00:05.000Z");
        insert_chunk(7, Some(5), r#""lo""#, "2026-01-01T00:00:07.000Z");
        conn.execute_batch(
            "INSERT INTO message_text_segments \
             (thread_id, message_id, sequence, started_at, ended_at, text, text_json)
             VALUES
               ('thread-1', 'm-stream', 5, '2026-01-01T00:00:02.500Z',
                '2026-01-01T00:00:02.600Z', '', NULL),
               ('thread-1', 'm-stream', 6, '2026-01-01T00:00:03.000Z',
                '2026-01-01T00:00:03.500Z', 'fallback', '\" encoded\"');",
        )
        .unwrap();

        let messages = load_thread_messages(&conn, "thread-1", true);
        assert_eq!(messages.len(), 2);

        let encoded = &messages[0];
        assert_eq!(encoded.get("id").and_then(Value::as_str), Some("m-encoded"));
        assert_eq!(
            encoded.get("text").and_then(Value::as_str),
            Some("encoded\0body")
        );
        assert!(!encoded.as_object().unwrap().contains_key("textSegments"));
        assert!(!encoded.as_object().unwrap().contains_key("encodedText"));
        assert!(!encoded.as_object().unwrap().contains_key("sequence"));
        assert!(!encoded.as_object().unwrap().contains_key("textEventSequence"));

        let streamed = &messages[1];
        assert_eq!(streamed.get("id").and_then(Value::as_str), Some("m-stream"));
        assert_eq!(streamed.get("text").and_then(Value::as_str), Some("oldHello"));
        let segments = streamed
            .get("textSegments")
            .and_then(Value::as_array)
            .expect("streaming segments");
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0]["sequence"], json!(5));
        assert_eq!(segments[0]["text"], json!("Hello"));
        assert_eq!(
            segments[0]["endedAt"],
            json!("2026-01-01T00:00:07.000Z")
        );
        assert_eq!(segments[1]["sequence"], json!(6));
        assert_eq!(segments[1]["text"], json!(" encoded"));
        assert_eq!(
            segments[1]["endedAt"],
            json!("2026-01-01T00:00:03.500Z")
        );
    }

    #[cfg(unix)]
    #[test]
    fn polling_readers_see_new_commits_and_replaced_databases() {
        let dir = std::env::temp_dir().join(crate::os_random::uuid_v4());
        std::fs::create_dir(&dir).unwrap();
        let live = dir.join("live");
        std::fs::create_dir(&live).unwrap();
        let path = live.join("state.sqlite");
        let pool = readers::Pool::new();
        let value = |conn: &Connection| {
            conn.query_row("SELECT n FROM numbers", [], |row| row.get::<_, i64>(0))
                .unwrap()
        };
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL; CREATE TABLE numbers(n); INSERT INTO numbers VALUES (1)",
            )
            .unwrap();
        assert_eq!(pool.read(&path, value), Some(1));
        writer.execute("UPDATE numbers SET n = 2", []).unwrap();
        assert_eq!(pool.read(&path, value), Some(2));
        drop(writer);
        // Like migration recovery, move the DB and its WAL/SHM files together.
        std::fs::rename(&live, dir.join("previous")).unwrap();
        std::fs::create_dir(&live).unwrap();
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE numbers(n); INSERT INTO numbers VALUES (3)")
            .unwrap();
        assert_eq!(pool.read(&path, value), Some(3));
        drop(pool);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn state_fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../gate/schema.sql"))
            .unwrap();
        conn
    }

    fn seed_live_and_deleted_threads(conn: &Connection) {
        let at = "2026-07-24T00:00:00.000Z";
        for (thread_id, deleted_at) in [("thread-live", None), ("thread-deleted", Some(at))] {
            conn.execute(
                "INSERT INTO projection_threads \
                 (thread_id, project_id, title, model_selection_json, created_at, updated_at, deleted_at) \
                 VALUES (?1, 'project-1', ?2, \
                   '{\"provider\":\"codex\",\"model\":\"gpt-5\"}', ?3, ?3, ?4)",
                rusqlite::params![thread_id, format!("Thread {thread_id}"), at, deleted_at],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO projection_thread_messages \
                 (message_id, thread_id, role, text, is_streaming, created_at, updated_at) \
                 VALUES (?1, ?2, 'user', ?3, 0, ?4, ?4)",
                rusqlite::params![
                    format!("message-{thread_id}"),
                    thread_id,
                    format!("body-{thread_id}"),
                    at
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO projection_thread_activities \
                 (activity_id, thread_id, tone, kind, summary, payload_json, created_at, sequence) \
                 VALUES (?1, ?2, 'info', 'runtime.note', ?3, '{}', ?4, 1)",
                rusqlite::params![
                    format!("activity-{thread_id}"),
                    thread_id,
                    format!("summary-{thread_id}"),
                    at
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO projection_turns \
                 (thread_id, turn_id, state, requested_at, checkpoint_files_json) \
                 VALUES (?1, ?2, 'completed', ?3, '[]')",
                rusqlite::params![thread_id, format!("turn-{thread_id}"), at],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO projection_thread_active_tools \
                 (thread_id, item_id, turn_id, started_at, started_event_id) \
                 VALUES (?1, ?2, ?3, ?4, 'event-1')",
                rusqlite::params![
                    thread_id,
                    format!("tool-{thread_id}"),
                    format!("turn-{thread_id}"),
                    at
                ],
            )
            .unwrap();
        }
    }

    #[test]
    fn snapshot_keeps_soft_deleted_row_without_bodies() {
        let conn = state_fixture();
        seed_live_and_deleted_threads(&conn);

        let threads = load_threads(&conn, false);
        let find = |id: &str| {
            threads
                .iter()
                .find(|thread| get(thread, "id").as_str() == Some(id))
                .unwrap_or_else(|| panic!("missing thread {id}"))
        };

        let live = find("thread-live");
        assert_eq!(
            load_threads_filtered(&conn, false, Some("thread-live")),
            std::slice::from_ref(live)
        );
        assert_eq!(live.get("messages").unwrap().as_array().unwrap().len(), 1);
        assert_eq!(live.get("activities").unwrap().as_array().unwrap().len(), 1);
        assert_eq!(
            live.get("activeTools").unwrap().as_array().unwrap().len(),
            1
        );
        assert_eq!(live["latestTurn"]["turnId"], json!("turn-thread-live"));

        let deleted = find("thread-deleted");
        assert!(!deleted["deletedAt"].is_null());
        assert_eq!(deleted.get("messages"), Some(&json!([])));
        assert_eq!(deleted.get("activities"), Some(&json!([])));
        assert_eq!(deleted.get("activeTools"), Some(&json!([])));
        assert!(deleted.get("latestTurn").unwrap().is_null());
    }

    #[test]
    fn detail_lookup_hides_soft_deleted_threads() {
        let conn = state_fixture();
        seed_live_and_deleted_threads(&conn);

        assert!(
            thread_detail_snapshot(&conn, "thread-deleted")
                .unwrap()
                .is_null()
        );
        assert!(
            thread_detail_snapshot(&conn, "thread-missing")
                .unwrap()
                .is_null()
        );

        let detail = thread_detail_snapshot(&conn, "thread-live").unwrap();
        assert_eq!(detail["thread"]["id"], json!("thread-live"));
        assert_eq!(detail["thread"]["messages"].as_array().unwrap().len(), 1);
        assert!(detail.get("historyRevisionSequence").is_some());
    }

    #[test]
    fn thread_summary_metadata_is_derived_from_projection_rows() {
        let conn = state_fixture();
        let at = "2026-07-24T00:00:00.000Z";
        conn.execute(
            "INSERT INTO projection_threads \
             (thread_id, project_id, title, model_selection_json, created_at, updated_at, \
              latest_user_message_at, pending_approval_count, pending_user_input_count, \
              has_actionable_proposed_plan) \
             VALUES ('thread-1', 'project-1', 'Thread', \
               '{\"provider\":\"codex\",\"model\":\"gpt-5\"}', ?1, ?1, \
               '2026-01-01T00:00:00.000Z', 0, 0, 1)",
            rusqlite::params![at],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO projection_thread_messages \
             (message_id, thread_id, role, text, is_streaming, created_at, updated_at, source) \
             VALUES \
               ('m-user-1', 'thread-1', 'user', 'one', 0, '2026-07-20T00:00:00.000Z', '2026-07-20T00:00:00.000Z', 'native'), \
               ('m-user-2', 'thread-1', 'user', 'two', 0, '2026-07-22T00:00:00.000Z', '2026-07-22T00:00:00.000Z', 'native'), \
               ('m-assistant', 'thread-1', 'assistant', 'reply', 0, '2026-07-23T00:00:00.000Z', '2026-07-23T00:00:00.000Z', 'native'); \
             INSERT INTO projection_pending_interactions \
             (interaction_kind, request_id, thread_id, lifecycle_generation, status, created_at) \
             VALUES \
               ('approval', 'req-approval', 'thread-1', 'gen-1', 'pending', '2026-07-20T00:00:00.000Z'), \
               ('approval', 'req-retry', 'thread-1', 'gen-1', 'retryable', '2026-07-20T00:00:01.000Z'), \
               ('approval', 'req-uncertain', 'thread-1', 'gen-1', 'uncertain', '2026-07-20T00:00:02.000Z'), \
               ('user-input', 'req-input', 'thread-1', NULL, 'pending', '2026-07-20T00:00:03.000Z'), \
               ('user-input', 'req-confirmed', 'thread-1', NULL, 'confirmed', '2026-07-20T00:00:04.000Z'); \
             INSERT INTO projection_turns \
             (thread_id, turn_id, state, requested_at, checkpoint_files_json) \
             VALUES \
               ('thread-1', 'turn-old', 'completed', '2026-07-20T00:00:00.000Z', '[]'), \
               ('thread-1', 'turn-new', 'completed', '2026-07-22T00:00:00.000Z', '[]'); \
             INSERT INTO projection_thread_proposed_plans \
             (plan_id, thread_id, turn_id, plan_markdown, created_at, updated_at, implemented_at) \
             VALUES \
               ('plan-old', 'thread-1', 'turn-old', 'old', '2026-07-20T00:00:00.000Z', '2026-07-20T00:00:00.000Z', NULL), \
               ('plan-new', 'thread-1', 'turn-new', 'new', '2026-07-22T00:00:00.000Z', '2026-07-22T00:00:00.000Z', '2026-07-23T00:00:00.000Z');",
        )
        .unwrap();

        // Stored summary columns still back the shell snapshot.
        let raw = load_threads(&conn, false);
        let raw_thread = raw
            .iter()
            .find(|thread| get(thread, "id").as_str() == Some("thread-1"))
            .unwrap();
        assert_eq!(raw_thread["latestUserMessageAt"], json!("2026-01-01T00:00:00.000Z"));
        assert_eq!(raw_thread["hasPendingApprovals"], json!(false));
        assert_eq!(raw_thread["hasActionableProposedPlan"], json!(true));

        let detail = thread_detail_snapshot(&conn, "thread-1").unwrap();
        let thread = &detail["thread"];
        assert_eq!(thread["latestUserMessageAt"], json!("2026-07-22T00:00:00.000Z"));
        assert_eq!(thread["hasPendingApprovals"], json!(true));
        assert_eq!(thread["hasPendingUserInput"], json!(true));
        assert_eq!(thread["hasActionableProposedPlan"], json!(false));

        // Without a matching turn plan, the newest plan of the thread wins.
        assert!(latest_proposed_plan_is_actionable(
            &[json!({"id": "p1", "turnId": "other",
                     "updatedAt": "2026-01-02T00:00:00.000Z", "implementedAt": null})],
            &json!({"turnId": "missing"}),
        ));
    }

    #[test]
    fn messages_bind_requested_turns_only_for_user_turn_starts() {
        let conn = message_fixture();
        conn.execute_batch(
            "CREATE TABLE projection_turns (
                thread_id TEXT, turn_id TEXT, pending_message_id TEXT
            );",
        )
        .unwrap();
        let insert_message = |id: &str, role: &str, starts_new_turn: Option<i64>| {
            conn.execute(
                "INSERT INTO projection_thread_messages \
                 (message_id, thread_id, turn_id, role, text, is_streaming, created_at, \
                  updated_at, source, sequence, starts_new_turn) \
                 VALUES (?1, 'thread-1', NULL, ?2, 'body', 0, ?3, ?3, 'native', 1, ?4)",
                rusqlite::params![id, role, "2026-01-01T00:00:00.000Z", starts_new_turn],
            )
            .unwrap();
        };
        insert_message("m-user", "user", Some(1));
        insert_message("m-continued", "user", Some(0));
        insert_message("m-assistant", "assistant", None);
        conn.execute_batch(
            "INSERT INTO projection_turns (thread_id, turn_id, pending_message_id) VALUES
               ('thread-1', 't1', 'm-user'),
               ('thread-1', 't2', 'm-continued'),
               ('thread-1', 't3', 'm-assistant');",
        )
        .unwrap();

        let messages = load_thread_messages(&conn, "thread-1", true);
        let turn_id = |id: &str| {
            messages
                .iter()
                .find(|m| m.get("id").and_then(Value::as_str) == Some(id))
                .and_then(|m| m.get("turnId"))
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        assert_eq!(turn_id("m-user"), Some("t1".to_string()));
        assert_eq!(turn_id("m-continued"), None);
        assert_eq!(turn_id("m-assistant"), None);
    }

    #[test]
    fn shell_snapshot_filters_soft_deleted_rows_but_keeps_archived_threads() {
        let at = "2026-07-24T00:00:00.000Z";
        let snap = json!({
            "snapshotSequence": 42,
            "updatedAt": at,
            "spaces": [
                {"id": "space-live", "name": "Live", "updatedAt": at, "deletedAt": null},
                {"id": "space-deleted", "name": "Deleted", "updatedAt": at, "deletedAt": at}
            ],
            "projects": [
                {"id": "project-live", "title": "Live", "updatedAt": at, "deletedAt": null},
                {"id": "project-deleted", "title": "Deleted", "updatedAt": at, "deletedAt": at}
            ],
            "threads": [
                {"id": "thread-live", "projectId": "project-live", "title": "Live",
                 "createdAt": at, "updatedAt": at, "archivedAt": null, "deletedAt": null},
                {"id": "thread-archived", "projectId": "project-live", "title": "Archived",
                 "createdAt": at, "updatedAt": at, "archivedAt": at, "deletedAt": null},
                {"id": "thread-deleted", "projectId": "project-live", "title": "Deleted",
                 "createdAt": at, "updatedAt": at, "archivedAt": null, "deletedAt": at}
            ]
        });

        let shell = shell_snapshot_from_read_model(&snap, vec![json!({"id": "codex"})], false, None);
        let ids = |key: &str| -> Vec<String> {
            shell[key]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|row| row.get("id").and_then(Value::as_str).map(str::to_string))
                .collect()
        };
        assert_eq!(ids("spaces"), vec!["space-live"]);
        assert_eq!(ids("projects"), vec!["project-live"]);
        assert_eq!(ids("threads"), vec!["thread-live", "thread-archived"]);
        assert!(!shell["threads"][1]
            .as_object()
            .unwrap()
            .contains_key("latestReplyPreview"));
        assert_eq!(shell["snapshotSequence"], json!(42));
        assert_eq!(shell["updatedAt"], json!(at));
        assert_eq!(shell["providers"], json!([{"id": "codex"}]));
    }

    #[test]
    fn latest_reply_preview_excludes_archived_and_soft_deleted_threads() {
        let conn = state_fixture();
        let at = "2026-07-24T00:00:00.000Z";
        for (thread_id, archived_at, deleted_at) in [
            ("thread-live", None, None),
            ("thread-archived", Some(at), None),
            ("thread-deleted", None, Some(at)),
        ] {
            conn.execute(
                "INSERT INTO projection_threads \
                 (thread_id, project_id, title, model_selection_json, created_at, updated_at, \
                  archived_at, deleted_at) \
                 VALUES (?1, 'project-1', 'Thread', \
                   '{\"provider\":\"codex\",\"model\":\"gpt-5\"}', ?2, ?2, ?3, ?4)",
                rusqlite::params![thread_id, at, archived_at, deleted_at],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO projection_thread_messages \
                 (message_id, thread_id, role, text, is_streaming, created_at, updated_at) \
                 VALUES (?1, ?2, 'assistant', ?3, 0, ?4, ?4)",
                rusqlite::params![
                    format!("message-{thread_id}"),
                    thread_id,
                    format!("reply-{thread_id}"),
                    at
                ],
            )
            .unwrap();
        }

        let threads = load_threads(&conn, false);
        let find = |id: &str| {
            threads
                .iter()
                .find(|thread| get(thread, "id").as_str() == Some(id))
                .unwrap_or_else(|| panic!("missing thread {id}"))
        };
        assert_eq!(
            find("thread-live")["latestReplyPreview"],
            json!("reply-thread-live")
        );
        assert!(
            !find("thread-archived")
                .as_object()
                .unwrap()
                .contains_key("latestReplyPreview")
        );
        assert!(
            !find("thread-deleted")
                .as_object()
                .unwrap()
                .contains_key("latestReplyPreview")
        );
    }

    #[test]
    fn thread_latest_reply_preview_formats_like_upstream() {
        let stored = |text: &str,
                      text_truncated: bool,
                      encoded: Option<&str>,
                      encoded_truncated: bool| {
            format_thread_latest_reply_preview(text, text_truncated, encoded, encoded_truncated)
        };

        assert_eq!(
            stored(
                "I'd like to run `gh workflow run release.yml`\n\nto **time** the [cached build](https://ci.example/run/1).\n```sh\nbun run build\n```",
                false,
                None,
                false,
            ),
            Some(
                "I'd like to run gh workflow run release.yml to time the cached build. bun run build"
                    .to_string()
            )
        );
        for empty in ["", " \n\n ", "![diagram](./diagram.png)"] {
            assert_eq!(stored(empty, false, None, false), None);
        }

        let long = format!(
            "{}\u{1F1EE}\u{1F1F9} tail",
            "a".repeat(THREAD_LATEST_REPLY_PREVIEW_MAX_LENGTH - 2)
        );
        assert_eq!(
            stored(&long, false, None, false),
            Some(format!(
                "{}\u{2026}",
                "a".repeat(THREAD_LATEST_REPLY_PREVIEW_MAX_LENGTH - 2)
            ))
        );
        assert_eq!(
            stored(
                "Short head of a [much](https://example.com) longer",
                true,
                None,
                false,
            ),
            Some("Short head of a much longer\u{2026}".to_string())
        );

        let encoded_valid = serde_json::to_string("Kept\0 **intact**").unwrap();
        assert_eq!(
            stored("lossy", false, Some(&encoded_valid), false),
            Some("Kept\0 intact".to_string())
        );
        assert_eq!(
            stored("Plain column", false, Some("{not json"), false),
            Some("Plain column".to_string())
        );
        let long_encoded = serde_json::to_string(&format!(
            "{}end",
            "word ".repeat(THREAD_LATEST_REPLY_PREVIEW_SOURCE_LENGTH)
        ))
        .unwrap();
        let long_preview = stored("lossy", false, Some(&long_encoded), false).unwrap();
        assert_eq!(
            long_preview.encode_utf16().count(),
            THREAD_LATEST_REPLY_PREVIEW_MAX_LENGTH
        );

        let encoded_raw = serde_json::to_string("Kept \"intact\"").unwrap();
        let encoded_prefix = format!("{}\\u00", &encoded_raw[..encoded_raw.len() - 1]);
        assert_eq!(
            stored("lossy", false, Some(&encoded_prefix), true),
            Some("Kept \"intact\"\u{2026}".to_string())
        );
        assert_eq!(
            stored("Fallback **text**", false, Some("{not json"), true),
            Some("Fallback text".to_string())
        );
    }

    #[test]
    fn markdown_plain_text_matches_upstream_reductions() {
        assert_eq!(
            markdown_to_plain_text(
                "## Summary\n\nFixed **6** off-scale paddings across the _settings_ screens:\n- [x] `SettingsView`\n- See [the PR](https://github.com/acme/app/pull/2186)"
            ),
            "Summary Fixed 6 off-scale paddings across the settings screens: \u{00B7} SettingsView \u{00B7} See the PR"
        );
        assert_eq!(
            markdown_to_plain_text("Run this:\n```bash\nbun run test\n```\nThen ship."),
            "Run this: bun run test Then ship."
        );
        assert_eq!(
            markdown_to_plain_text("  first line\r\n\r\n\tsecond   line \n"),
            "first line second line"
        );
        assert_eq!(markdown_to_plain_text("![screenshot](./shot.png)"), "");
        assert_eq!(
            markdown_to_plain_text("![before](./a.png)\n\n![after](./b.png)"),
            ""
        );
        assert_eq!(markdown_to_plain_text(" \n\t "), "");
        assert_eq!(
            markdown_to_plain_text("A [link][ref] and \\*literal\\*\n\n[ref]: https://example.com"),
            "A link and *literal*"
        );
    }

    #[test]
    fn truncate_plain_text_keeps_graphemes_whole() {
        assert_eq!(
            truncate_plain_text("All four PRs are merged.", 24),
            "All four PRs are merged."
        );
        assert_eq!(
            truncate_plain_text("All four PRs are merged into main.", 18),
            "All four PRs are\u{2026}"
        );
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        assert_eq!(
            truncate_plain_text(&format!("ab{family}cd"), 6),
            "ab\u{2026}"
        );
        assert_eq!(
            truncate_plain_text(&format!("ab{family}cd"), 11),
            format!("ab{family}\u{2026}")
        );
        let flags = "\u{1F1EE}\u{1F1F9}\u{1F1EE}\u{1F1F9}";
        assert_eq!(
            truncate_plain_text(&format!("ok {flags}"), 6),
            "ok\u{2026}"
        );
        assert_eq!(
            truncate_plain_text(&format!("ok {flags}"), 8),
            "ok \u{1F1EE}\u{1F1F9}\u{2026}"
        );
        assert_eq!(
            truncate_plain_text("cafe\u{0301} au lait", 6),
            "cafe\u{0301}\u{2026}"
        );
    }

    fn insert_preview_thread(
        conn: &Connection,
        thread_id: &str,
        archived_at: Option<&str>,
        deleted_at: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO projection_threads \
             (thread_id, project_id, title, model_selection_json, created_at, updated_at, \
              archived_at, deleted_at) \
             VALUES (?1, 'project-1', ?2, \
               '{\"provider\":\"codex\",\"model\":\"gpt-5\"}', \
               '2026-11-16T10:00:00.000Z', '2026-11-16T10:00:00.000Z', ?3, ?4)",
            rusqlite::params![thread_id, format!("Thread {thread_id}"), archived_at, deleted_at],
        )
        .unwrap();
    }

    #[test]
    fn latest_reply_preview_selects_newest_settled_assistant_with_text() {
        let conn = state_fixture();
        insert_preview_thread(&conn, "thread-tie", None, None);
        insert_preview_thread(&conn, "thread-encoded", None, None);
        insert_preview_thread(&conn, "thread-malformed", None, None);
        insert_preview_thread(&conn, "thread-empty-json", None, None);
        let at = "2026-11-16T10:01:00.000Z";
        let insert = |id: &str, thread: &str, role: &str, text: &str, streaming: i64, created: &str, text_json: Option<&str>| {
            conn.execute(
                "INSERT INTO projection_thread_messages \
                 (message_id, thread_id, role, text, text_json, is_streaming, created_at, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                rusqlite::params![id, thread, role, text, text_json, streaming, created],
            )
            .unwrap();
        };
        // Same timestamp: the higher message id wins.
        insert("m-a", "thread-tie", "assistant", "Alpha", 0, at, None);
        insert("m-b", "thread-tie", "assistant", "Beta", 0, at, None);
        insert("m-user", "thread-tie", "user", "User later", 0, "2026-11-16T10:05:00.000Z", None);
        insert(
            "m-empty",
            "thread-tie",
            "assistant",
            "",
            0,
            "2026-11-16T10:06:00.000Z",
            None,
        );
        insert(
            "m-stream",
            "thread-tie",
            "assistant",
            "Still streaming",
            1,
            "2026-11-16T10:07:00.000Z",
            None,
        );

        // A JSON-only row with empty TEXT column is still a candidate.
        let encoded = serde_json::to_string("Encoded **only**").unwrap();
        insert(
            "m-1",
            "thread-encoded",
            "assistant",
            "",
            0,
            at,
            Some(&encoded),
        );
        // Malformed JSON falls back to the TEXT column.
        insert(
            "m-1",
            "thread-malformed",
            "assistant",
            "Raw **fallback**",
            0,
            at,
            Some("{not json"),
        );
        // A valid JSON string that decodes to empty suppresses the preview
        // instead of falling back to the TEXT column; TEXT must be nonempty to
        // make the row a candidate.
        let empty_json = serde_json::to_string("").unwrap();
        insert(
            "m-1",
            "thread-empty-json",
            "assistant",
            "ignored column",
            0,
            at,
            Some(&empty_json),
        );

        let threads = load_threads(&conn, false);
        let find = |id: &str| {
            threads
                .iter()
                .find(|thread| get(thread, "id").as_str() == Some(id))
                .unwrap_or_else(|| panic!("missing thread {id}"))
        };
        assert_eq!(find("thread-tie")["latestReplyPreview"], json!("Beta"));
        assert_eq!(
            find("thread-encoded")["latestReplyPreview"],
            json!("Encoded only")
        );
        assert_eq!(
            find("thread-malformed")["latestReplyPreview"],
            json!("Raw fallback")
        );
        assert!(find("thread-empty-json")["latestReplyPreview"].is_null());
        assert!(
            !find("thread-empty-json")
                .as_object()
                .unwrap()
                .contains_key("latestReplyPreview")
        );
    }

    #[test]
    fn shell_thread_rows_carry_latest_reply_preview_but_detail_does_not() {
        let conn = state_fixture();
        let thread_ids = [
            "replied",
            "streaming",
            "tool-only",
            "user-only",
            "archived",
            "deleted",
            "encoded",
            "long-encoded",
            "long",
        ];
        for id in thread_ids {
            let archived = (id == "archived").then_some("2026-11-16T11:00:00.000Z");
            let deleted = (id == "deleted").then_some("2026-11-16T11:00:00.000Z");
            insert_preview_thread(&conn, id, archived, deleted);
        }
        let mut sequence = 0i64;
        let mut message = |thread: &str, role: &str, text: &str, minute: i64, streaming: bool, text_json: Option<&str>| {
            sequence += 1;
            let at = format!("2026-11-16T10:{minute:02}:00.000Z");
            conn.execute(
                "INSERT INTO projection_thread_messages \
                 (message_id, thread_id, turn_id, role, text, text_json, is_streaming, source, \
                  sequence, created_at, updated_at) \
                 VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, 'native', ?7, ?8, ?8)",
                rusqlite::params![
                    format!("{thread}-{sequence}"),
                    thread,
                    role,
                    text,
                    text_json,
                    if streaming { 1 } else { 0 },
                    sequence,
                    at
                ],
            )
            .unwrap();
        };
        message("replied", "assistant", "An earlier reply.", 1, false, None);
        message("replied", "user", "Merge them all", 2, false, None);
        message(
            "replied",
            "assistant",
            "## Done\n\nAll four PRs are **merged** into `main`.\n- Rerun the snapshot test",
            3,
            false,
            None,
        );
        // A reply still streaming never moves the preview; the last finished one stays.
        message("streaming", "assistant", "Finished answer.", 1, false, None);
        message("streaming", "assistant", "Still typ", 2, true, None);
        // A tools-only failed turn's empty assistant row and system notice are
        // skipped for the newest reply that said something.
        message("tool-only", "assistant", "Here is the plan.", 1, false, None);
        message("tool-only", "user", "Go ahead", 2, false, None);
        message("tool-only", "assistant", "", 3, false, None);
        message(
            "tool-only",
            "system",
            "Turn failed: provider error",
            4,
            false,
            None,
        );
        message("user-only", "user", "Anyone there?", 1, false, None);
        message("archived", "assistant", "Archived reply.", 1, false, None);
        message("deleted", "assistant", "Deleted reply.", 1, false, None);
        let encoded = serde_json::to_string("Encoded **reply** text").unwrap();
        message(
            "encoded",
            "assistant",
            "lossy copy",
            1,
            false,
            Some(&encoded),
        );
        let long_encoded = serde_json::to_string(&format!(
            "Encoded **reply** text{}\0tail",
            " ".repeat(8_000)
        ))
        .unwrap();
        message(
            "long-encoded",
            "assistant",
            "lossy copy",
            1,
            false,
            Some(&long_encoded),
        );
        message(
            "long",
            "assistant",
            &"word ".repeat(400),
            1,
            false,
            None,
        );

        let threads = load_threads(&conn, false);
        let find = |id: &str| {
            threads
                .iter()
                .find(|thread| get(thread, "id").as_str() == Some(id))
                .unwrap_or_else(|| panic!("missing thread {id}"))
        };
        let expected = [
            (
                "replied",
                "Done All four PRs are merged into main. \u{00B7} Rerun the snapshot test",
            ),
            ("streaming", "Finished answer."),
            ("tool-only", "Here is the plan."),
            ("encoded", "Encoded reply text"),
            ("long-encoded", "Encoded reply text\u{2026}"),
        ];
        for (id, preview) in expected {
            let raw = find(id);
            assert_eq!(raw["latestReplyPreview"], json!(preview), "raw {id}");
            let shell = to_thread_shell(raw);
            assert_eq!(shell["latestReplyPreview"], json!(preview), "shell {id}");
            let mut derived = raw.clone();
            apply_derived_thread_summary(&mut derived);
            let detail = to_projected_thread(&derived, true);
            assert!(
                !detail
                    .as_object()
                    .unwrap()
                    .contains_key("latestReplyPreview"),
                "detail unexpectedly has latestReplyPreview for {id}"
            );
        }
        for id in ["user-only", "archived", "deleted"] {
            let raw = find(id);
            assert!(
                !raw.as_object().unwrap().contains_key("latestReplyPreview"),
                "raw unexpectedly has latestReplyPreview for {id}"
            );
            let shell = to_thread_shell(raw);
            assert!(
                !shell.as_object().unwrap().contains_key("latestReplyPreview"),
                "shell unexpectedly has latestReplyPreview for {id}"
            );
        }
        let long_preview = find("long")["latestReplyPreview"].as_str().unwrap();
        assert_eq!(
            long_preview.encode_utf16().count(),
            THREAD_LATEST_REPLY_PREVIEW_MAX_LENGTH
        );
        assert!(long_preview.ends_with("word\u{2026}"));
    }

    #[test]
    fn pending_background_tasks_fold_notices_patches_and_ends() {
        let activities = vec![
            // A "Moved to background" notice announces t1 and t2.
            json!({"kind": "runtime.warning", "sequence": 1,
                   "createdAt": "2026-01-01T00:00:01.000Z", "id": "a1",
                   "payload": {"nativeEventType": "background_tasks_changed",
                               "data": {"tasks": [{"task_id": "t1"}, {"task_id": "t2"}]}}}),
            // t1 keeps running in the background.
            json!({"kind": "task.updated", "sequence": 2,
                   "createdAt": "2026-01-01T00:00:02.000Z", "id": "a2",
                   "payload": {"taskId": "t1", "status": "running", "isBackgrounded": true}}),
            // t2 ends.
            json!({"kind": "task.completed", "sequence": 3,
                   "createdAt": "2026-01-01T00:00:03.000Z", "id": "a3",
                   "payload": {"taskId": "t2"}}),
            // t3 is backgrounded by a patch.
            json!({"kind": "task.updated", "sequence": 4,
                   "createdAt": "2026-01-01T00:00:04.000Z", "id": "a4",
                   "payload": {"taskId": "t3", "status": "running", "isBackgrounded": true}}),
            // t1 fails and stops counting.
            json!({"kind": "task.updated", "sequence": 5,
                   "createdAt": "2026-01-01T00:00:05.000Z", "id": "a5",
                   "payload": {"taskId": "t1", "status": "failed"}}),
            // An unrelated runtime warning never changes the set.
            json!({"kind": "runtime.warning", "sequence": 6,
                   "createdAt": "2026-01-01T00:00:06.000Z", "id": "a6",
                   "payload": {"nativeEventType": "other",
                               "data": {"tasks": [{"task_id": "t9"}]}}}),
        ];

        assert_eq!(pending_background_task_count(&activities, Some("running")), 1);
        assert_eq!(pending_background_task_count(&activities, Some("stopped")), 0);
        assert_eq!(pending_background_task_count(&activities, Some("error")), 0);
        assert_eq!(pending_background_task_count(&activities, None), 0);
    }

    #[test]
    fn pending_background_tasks_order_by_sequence_then_lifecycle_rank() {
        let started = json!({"kind": "task.updated", "sequence": 7,
            "createdAt": "2026-01-01T00:00:07.000Z", "id": "a",
            "payload": {"taskId": "t1", "status": "running", "isBackgrounded": true}});
        let completed = json!({"kind": "task.completed", "sequence": 7,
            "createdAt": "2026-01-01T00:00:07.000Z", "id": "b", "payload": {"taskId": "t1"}});
        // Same sequence and timestamp: the end (rank 2) sorts after the start
        // (rank 1), so t1 ends regardless of input order.
        assert_eq!(pending_background_task_count(&[started.clone(), completed.clone()], Some("running")), 0);
        assert_eq!(pending_background_task_count(&[completed.clone(), started.clone()], Some("running")), 0);

        // A sequence-less end applies before a sequenced start.
        let unsequenced_end = json!({"kind": "task.completed",
            "createdAt": "2026-01-01T00:00:09.000Z", "id": "c", "payload": {"taskId": "t1"}});
        assert_eq!(
            pending_background_task_count(&[started, unsequenced_end], Some("running")),
            1
        );
    }

    #[test]
    fn shell_thread_reports_pending_background_tasks_for_live_session() {
        let conn = state_fixture();
        let at = "2026-07-24T00:00:00.000Z";
        for (thread_id, status) in [("thread-running", "running"), ("thread-stopped", "stopped")] {
            conn.execute(
                "INSERT INTO projection_threads \
                 (thread_id, project_id, title, model_selection_json, created_at, updated_at) \
                 VALUES (?1, 'project-1', 'Thread', \
                   '{\"provider\":\"codex\",\"model\":\"gpt-5\"}', ?2, ?2)",
                rusqlite::params![thread_id, at],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO projection_thread_sessions (thread_id, status, updated_at) \
                 VALUES (?1, ?2, ?3)",
                rusqlite::params![thread_id, status, at],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO projection_thread_activities \
                 (activity_id, thread_id, tone, kind, summary, payload_json, created_at, sequence) \
                 VALUES (?1, ?2, 'info', 'task.updated', 'bg', ?3, ?4, 1)",
                rusqlite::params![
                    format!("activity-{thread_id}"),
                    thread_id,
                    "{\"taskId\":\"task-1\",\"status\":\"running\",\"isBackgrounded\":true}",
                    at
                ],
            )
            .unwrap();
        }

        let threads = load_threads(&conn, false);
        let shell_count = |id: &str| {
            let thread = threads
                .iter()
                .find(|thread| get(thread, "id").as_str() == Some(id))
                .unwrap_or_else(|| panic!("missing thread {id}"));
            to_thread_shell(thread)
                .get("pendingBackgroundTaskCount")
                .and_then(Value::as_u64)
        };
        assert_eq!(shell_count("thread-running"), Some(1));
        assert_eq!(shell_count("thread-stopped"), Some(0));
    }

    fn insert_orchestration_event(
        conn: &Connection,
        event_id: &str,
        aggregate_kind: &str,
        stream_id: &str,
        stream_version: i64,
        event_type: &str,
        occurred_at: &str,
    ) {
        conn.execute(
            "INSERT INTO orchestration_events \
             (event_id, aggregate_kind, stream_id, stream_version, event_type, \
              occurred_at, actor_kind, payload_json, metadata_json) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'user', '{}', '{}')",
            rusqlite::params![
                event_id,
                aggregate_kind,
                stream_id,
                stream_version,
                event_type,
                occurred_at
            ],
        )
        .unwrap();
    }

    #[test]
    fn shell_flags_verify_empty_threads_conservatively() {
        let conn = state_fixture();
        let at = "2026-10-13T10:00:00.000Z";
        let empty = json!({"projects": [], "threads": []});

        // Empty journal: the empty thread shell is proven; nothing to repair.
        assert_eq!(shell_flags(&empty, &conn, true), (false, Some(true)));
        // Subscription snapshots never request the proof.
        assert_eq!(shell_flags(&empty, &conn, false), (false, None));

        // A durable project with no projection requires repair and is unverified.
        insert_orchestration_event(
            &conn,
            "e-project-created",
            "project",
            "project-1",
            0,
            "project.created",
            at,
        );
        assert_eq!(shell_flags(&empty, &conn, true), (true, Some(false)));

        // A live project projection clears repair; still no thread history.
        let projected = json!({
            "projects": [{"id": "project-1", "deletedAt": null}],
            "threads": []
        });
        assert_eq!(shell_flags(&projected, &conn, true), (false, Some(true)));

        // Thread history in the journal blocks the empty-thread proof.
        insert_orchestration_event(
            &conn,
            "e-thread-created",
            "thread",
            "thread-1",
            0,
            "thread.created",
            at,
        );
        assert_eq!(shell_flags(&projected, &conn, true), (false, Some(false)));

        // A live thread projection blocks it as well.
        let live_thread = json!({
            "projects": [{"id": "project-1", "deletedAt": null}],
            "threads": [{"id": "thread-1", "deletedAt": null}]
        });
        assert_eq!(shell_flags(&live_thread, &conn, true), (false, Some(false)));
    }

    #[test]
    fn shell_flags_treat_soft_deleted_projects_as_absent_for_repair() {
        let conn = state_fixture();
        let at = "2026-10-13T10:00:00.000Z";
        insert_orchestration_event(
            &conn,
            "e-created",
            "project",
            "project-1",
            0,
            "project.created",
            at,
        );
        let deleted = json!({
            "projects": [{"id": "project-1", "deletedAt": at}],
            "threads": []
        });

        // Soft-deleted project rows do not make the shell non-empty.
        assert_eq!(shell_flags(&deleted, &conn, true), (true, Some(false)));

        // Journal deletion clears the repair request; no thread history remains.
        insert_orchestration_event(
            &conn,
            "e-deleted",
            "project",
            "project-1",
            1,
            "project.deleted",
            at,
        );
        assert_eq!(shell_flags(&deleted, &conn, true), (false, Some(true)));
    }

    #[test]
    fn thread_rows_expose_project_import_provenance_only_when_completed() {
        let conn = state_fixture();
        let at = "2026-07-24T00:00:00.000Z";
        for (thread_id, origin) in [
            ("thread-completed", Some(("s1", "completed"))),
            ("thread-pending", Some(("s2", "pending"))),
            ("thread-ordinary", None),
        ] {
            conn.execute(
                "INSERT INTO projection_threads \
                 (thread_id, project_id, title, model_selection_json, created_at, updated_at) \
                 VALUES (?1, 'project-1', 'Thread', \
                   '{\"provider\":\"codex\",\"model\":\"gpt-5\"}', ?2, ?2)",
                rusqlite::params![thread_id, at],
            )
            .unwrap();
            if let Some((source_key, origin_status)) = origin {
                conn.execute(
                    "INSERT INTO project_import_origins \
                     (source_key, provider, source_home, external_id, project_id, thread_id, \
                      status, created_at) \
                     VALUES (?1, 'claude', '/tmp/source', ?1, 'project-1', ?2, ?3, ?4)",
                    rusqlite::params![source_key, thread_id, origin_status, at],
                )
                .unwrap();
            }
        }

        let threads = load_threads(&conn, false);
        let find = |id: &str| {
            threads
                .iter()
                .find(|thread| get(thread, "id").as_str() == Some(id))
                .unwrap_or_else(|| panic!("missing thread {id}"))
        };
        assert_eq!(
            find("thread-completed").get("isProjectImport"),
            Some(&json!(true))
        );
        assert!(
            find("thread-pending")
                .as_object()
                .unwrap()
                .get("isProjectImport")
                .is_none()
        );
        assert!(
            find("thread-ordinary")
                .as_object()
                .unwrap()
                .get("isProjectImport")
                .is_none()
        );
    }

    #[test]
    fn shell_thread_goal_defaults_empty_string_while_detail_omits_null_goal() {
        let conn = state_fixture();
        let at = "2026-07-24T00:00:00.000Z";
        for (thread_id, goal) in [
            ("thread-no-goal", None),
            ("thread-goal", Some("Ship parity")),
        ] {
            conn.execute(
                "INSERT INTO projection_threads \
                 (thread_id, project_id, title, model_selection_json, created_at, updated_at, goal) \
                 VALUES (?1, 'project-1', 'Thread', \
                   '{\"provider\":\"codex\",\"model\":\"gpt-5\"}', ?2, ?2, ?3)",
                rusqlite::params![thread_id, at, goal],
            )
            .unwrap();
        }

        let threads = load_threads(&conn, false);
        let shell = |id: &str| {
            let thread = threads
                .iter()
                .find(|thread| get(thread, "id").as_str() == Some(id))
                .unwrap_or_else(|| panic!("missing thread {id}"));
            to_thread_shell(thread)
        };
        assert_eq!(shell("thread-no-goal").get("goal"), Some(&json!("")));
        assert_eq!(
            shell("thread-goal").get("goal"),
            Some(&json!("Ship parity"))
        );

        let detail = thread_detail_snapshot(&conn, "thread-no-goal").unwrap();
        assert!(
            detail["thread"]
                .as_object()
                .unwrap()
                .get("goal")
                .is_none()
        );
    }

    #[test]
    fn thread_pull_requests_fall_back_to_legacy_slot_when_stored_links_are_absent_or_undecodable() {
        let conn = state_fixture();
        let at = "2026-07-24T00:00:00.000Z";
        let legacy_pr = r#"{"number":1,"title":"Legacy PR","url":"https://github.com/acme/repo/pull/1","baseBranch":"main","headBranch":"feature","state":"open"}"#;
        conn.execute(
            "INSERT INTO projection_threads \
             (thread_id, project_id, title, model_selection_json, created_at, updated_at, \
              last_known_pr_json) \
             VALUES ('thread-pr', 'project-1', 'Thread', \
               '{\"provider\":\"codex\",\"model\":\"gpt-5\"}', ?1, ?1, ?2)",
            rusqlite::params![at, legacy_pr],
        )
        .unwrap();

        let pull_requests = |conn: &Connection| {
            let threads = load_threads(conn, false);
            threads
                .iter()
                .find(|thread| get(thread, "id").as_str() == Some("thread-pr"))
                .and_then(|thread| thread.get("pullRequests"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };

        // A row the link backfill never reached exposes its single PR as a legacy link
        // stamped with the thread's updatedAt.
        let legacy = pull_requests(&conn);
        assert_eq!(legacy.len(), 1);
        assert_eq!(legacy[0]["source"], json!("legacy"));
        assert_eq!(legacy[0]["linkedAt"], json!(at));
        assert_eq!(legacy[0]["pullRequest"]["number"], json!(1));

        // Stored links win over the legacy slot.
        let stored = r#"[{"pullRequest":{"number":2,"title":"Second","url":"https://github.com/acme/repo/pull/2","baseBranch":"main","headBranch":"second","state":"merged"},"source":"agent","linkedAt":"2026-07-25T00:00:00.000Z"}]"#;
        conn.execute(
            "UPDATE projection_threads SET pull_requests_json = ?1 WHERE thread_id = 'thread-pr'",
            rusqlite::params![stored],
        )
        .unwrap();
        let links = pull_requests(&conn);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0]["source"], json!("agent"));
        assert_eq!(links[0]["pullRequest"]["number"], json!(2));

        // A list this build cannot fully decode reads as the legacy slot, never fatal.
        let undecodable = r#"[{"pullRequest":{"number":2,"title":"Second","url":"https://github.com/acme/repo/pull/2","baseBranch":"main","headBranch":"second","state":"merged"},"source":"future-source","linkedAt":"2026-07-25T00:00:00.000Z"}]"#;
        conn.execute(
            "UPDATE projection_threads SET pull_requests_json = ?1 WHERE thread_id = 'thread-pr'",
            rusqlite::params![undecodable],
        )
        .unwrap();
        let fallback = pull_requests(&conn);
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0]["source"], json!("legacy"));
        assert_eq!(fallback[0]["pullRequest"]["number"], json!(1));
    }

    #[test]
    fn read_model_updated_at_aggregates_lifecycle_timestamps() {
        let newest = "2026-07-24T00:00:09.000Z";
        let base = "2026-07-24T00:00:01.000Z";
        let cases = [
            json!({"updatedAt": base, "messages": [{"updatedAt": newest}]}),
            json!({"updatedAt": base, "proposedPlans": [{"updatedAt": newest}]}),
            json!({"updatedAt": base, "activities": [{"createdAt": newest}]}),
            json!({"updatedAt": base, "pendingInteractions": [{"createdAt": base,
                                                               "responseRequestedAt": newest}]}),
            json!({"updatedAt": base, "pendingInteractions": [{"createdAt": base,
                                                               "resolvedAt": newest}]}),
            json!({"updatedAt": base, "checkpoints": [{"completedAt": newest}]}),
            json!({"updatedAt": base,
                   "latestTurn": {"requestedAt": base, "startedAt": base,
                                  "completedAt": newest}}),
            json!({"updatedAt": base, "session": {"updatedAt": newest}}),
        ];
        for thread in &cases {
            assert_eq!(
                read_model_updated_at(&[], &[], std::slice::from_ref(thread), None, None),
                newest,
                "case {thread}"
            );
        }

        // The projection cursor rows extend the base fence.
        assert_eq!(
            read_model_updated_at(&[], &[], &[], Some(newest), None),
            newest
        );
        assert_eq!(read_model_updated_at(&[], &[], &[], None, None), snapshot_epoch());
    }

    #[test]
    fn shell_updated_at_ignores_heavy_rows_but_tracks_turns_and_sessions() {
        let snap = json!({
            "spaces": [{"updatedAt": "2026-07-24T00:00:01.000Z"}],
            "projects": [{"updatedAt": "2026-07-24T00:00:02.000Z"}],
            "threads": [{
                "updatedAt": "2026-07-24T00:00:03.000Z",
                "messages": [{"updatedAt": "2026-07-24T00:00:30.000Z"}],
                "proposedPlans": [{"updatedAt": "2026-07-24T00:00:30.000Z"}],
                "activities": [{"createdAt": "2026-07-24T00:00:30.000Z"}],
                "checkpoints": [{"completedAt": "2026-07-24T00:00:30.000Z"}],
                "latestTurn": {"completedAt": "2026-07-24T00:00:04.000Z"},
                "session": {"updatedAt": "2026-07-24T00:00:05.000Z"}
            }]
        });
        assert_eq!(shell_updated_at(&snap, None, None), "2026-07-24T00:00:05.000Z");
        assert_eq!(
            shell_updated_at(&snap, Some("2026-07-24T00:00:06.000Z"), None),
            "2026-07-24T00:00:06.000Z"
        );

        // Without turns, sessions, or heavy rows only the base rows count.
        let base_only = json!({
            "spaces": [],
            "projects": [{"updatedAt": "2026-07-24T00:00:02.000Z"}],
            "threads": [{"updatedAt": "2026-07-24T00:00:03.000Z"}]
        });
        assert_eq!(
            shell_updated_at(&base_only, None, None),
            "2026-07-24T00:00:03.000Z"
        );
        assert_eq!(shell_updated_at(&json!({}), None, None), snapshot_epoch());
    }

    #[test]
    fn read_model_fence_uses_activity_rows_and_projection_state_the_shell_ignores() {
        let conn = state_fixture();
        conn.execute(
            "INSERT INTO projection_threads \
             (thread_id, project_id, title, model_selection_json, created_at, updated_at) \
             VALUES ('thread-1', 'project-1', 'Thread', \
               '{\"provider\":\"codex\",\"model\":\"gpt-5\"}', \
               '2026-07-24T00:00:01.000Z', '2026-07-24T00:00:01.000Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_thread_activities \
             (activity_id, thread_id, tone, kind, summary, payload_json, created_at, sequence) \
             VALUES ('activity-1', 'thread-1', 'info', 'runtime.note', 'note', '{}', \
               '2026-07-24T00:00:09.000Z', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_state (projector, last_applied_sequence, updated_at) \
             VALUES \
               ('projection.hot', 7, '2026-07-24T00:00:10.000Z'), \
               ('projection.thread-shell-summaries', 7, '2026-07-24T00:00:10.000Z')",
            [],
        )
        .unwrap();

        let model = read_model(&conn).unwrap();
        assert_eq!(model["snapshotSequence"], json!(7));
        assert_eq!(model["updatedAt"], json!("2026-07-24T00:00:10.000Z"));
        assert_eq!(
            shell_updated_at(&model, projection_state_updated_at(&conn).as_deref(), None),
            "2026-07-24T00:00:10.000Z"
        );

        // Without the cursor row the activity alone fences the full model while
        // the shell (which loads no activities) falls back to the thread row.
        conn.execute("DELETE FROM projection_state", []).unwrap();
        let model = read_model(&conn).unwrap();
        assert_eq!(model["updatedAt"], json!("2026-07-24T00:00:09.000Z"));
        assert_eq!(
            shell_updated_at(&model, projection_state_updated_at(&conn).as_deref(), None),
            "2026-07-24T00:00:01.000Z"
        );
    }

    fn object_keys(value: &Value) -> std::collections::BTreeSet<String> {
        value
            .as_object()
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default()
    }

    #[test]
    fn thread_detail_and_shell_project_upstream_wire_fields() {
        let conn = state_fixture();
        let at = "2026-07-24T00:00:00.000Z";
        conn.execute(
            "INSERT INTO projection_threads \
             (thread_id, project_id, title, model_selection_json, created_at, updated_at, \
              latest_user_message_at, latest_human_message_at, pending_approval_count, \
              pending_user_input_count, has_actionable_proposed_plan, goal, \
              pinned_messages_json, notes) \
             VALUES ('thread-1', 'project-1', 'Thread', \
               '{\"provider\":\"codex\",\"model\":\"gpt-5\"}', ?1, ?1, ?1, ?1, 2, 0, 1, \
               'Ship it', '[]', 'note')",
            rusqlite::params![at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_thread_sessions \
             (thread_id, status, provider_name, provider_session_id, provider_thread_id, \
              active_turn_id, last_error, runtime_mode, last_activity_at, last_progress_at, \
              provider_instance_id, supports_native_turn_steering, updated_at) \
             VALUES ('thread-1', 'running', 'codex', 'ps-1', 'pt-1', 'turn-1', NULL, \
               'full-access', NULL, NULL, 'inst-1', 1, ?1)",
            rusqlite::params![at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_turns \
             (thread_id, turn_id, state, requested_at, started_at, completed_at, \
              checkpoint_turn_count, checkpoint_ref, checkpoint_status, checkpoint_files_json) \
             VALUES ('thread-1', 'turn-1', 'completed', ?1, ?1, ?1, 1, 'ref-1', 'ready', '[]')",
            rusqlite::params![at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_thread_messages \
             (message_id, thread_id, turn_id, role, text, is_streaming, created_at, updated_at, source) \
             VALUES ('m-1', 'thread-1', NULL, 'user', 'hello', 0, ?1, ?1, 'native')",
            rusqlite::params![at],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_thread_activities \
             (activity_id, thread_id, turn_id, tone, kind, summary, payload_json, created_at, sequence) \
             VALUES ('a-1', 'thread-1', NULL, 'info', 'runtime.note', 'note', '{}', ?1, NULL)",
            rusqlite::params![at],
        )
        .unwrap();

        let raw_threads = load_threads(&conn, true);
        let raw = raw_threads
            .iter()
            .find(|thread| get(thread, "id").as_str() == Some("thread-1"))
            .unwrap();
        let shell = to_thread_shell(raw);
        let mut derived = raw.clone();
        apply_derived_thread_summary(&mut derived);
        let detail = to_projected_thread(&derived, true);
        let full = to_projected_thread(&derived, false);

        let shell_keys = object_keys(&shell);
        for key in [
            "latestReplyPreview",
            "latestTurnId",
            "pendingApprovalCount",
            "pendingUserInputCount",
            "deletedAt",
            "notes",
            "pinnedMessages",
            "goalAchievements",
        ] {
            assert!(!shell_keys.contains(key), "shell unexpectedly has {key}");
        }
        for key in [
            "sidechatSourceThreadId",
            "sidechatContext",
            "sidechatLastActivityAt",
            "sidechatExpiredAt",
            "goalStartedAt",
            "goalPausedAt",
            "usageLimitRecoveryLastResetAt",
            "usageLimitRecoverySource",
        ] {
            assert!(shell_keys.contains(key), "shell missing {key}");
        }
        assert_eq!(shell["goal"], json!("Ship it"));
        assert_eq!(shell["hasPendingApprovals"], json!(true));
        assert_eq!(shell["hasPendingUserInput"], json!(false));
        assert_eq!(shell["hasActionableProposedPlan"], json!(true));
        let session = &shell["session"];
        assert_eq!(session["supportsNativeTurnSteering"], json!(true));
        assert_eq!(session["providerInstanceId"], json!("inst-1"));
        let session_keys = object_keys(session);
        assert!(!session_keys.contains("providerSessionId"));
        assert!(!session_keys.contains("providerThreadId"));

        let detail_keys = object_keys(&detail);
        for key in [
            "latestReplyPreview",
            "latestTurnId",
            "pendingApprovalCount",
            "pendingUserInputCount",
        ] {
            assert!(!detail_keys.contains(key), "detail unexpectedly has {key}");
        }
        assert_eq!(detail["notes"], json!("note"));
        assert_eq!(detail["pinnedMessages"], json!([]));
        assert_eq!(detail["goal"], json!("Ship it"));
        assert_eq!(detail["latestHumanMessageAt"], json!(at));
        assert!(!detail_keys.contains("goalStartedAt"));
        assert!(detail["sidechatSourceThreadId"].is_null());
        assert_eq!(detail["checkpoints"][0]["startedAt"], json!(at));
        assert!(full["checkpoints"][0].get("startedAt").is_none());
        let message = &detail["messages"][0];
        let message_keys = object_keys(message);
        for key in [
            "attachments",
            "skills",
            "mentions",
            "dispatchMode",
            "dispatchOrigin",
            "startsNewTurn",
            "asyncUserInput",
            "textSegments",
            "sequence",
            "encodedText",
        ] {
            assert!(
                !message_keys.contains(key),
                "message unexpectedly has {key}"
            );
        }
        assert_eq!(message["source"], json!("native"));
        assert_eq!(message["streaming"], json!(false));
        assert!(message["turnId"].is_null());
        let activity = &detail["activities"][0];
        assert!(activity.get("sequence").is_none());
        assert!(activity["turnId"].is_null());
    }

    #[test]
    fn thread_summary_keeps_stored_latest_human_message_at() {
        let conn = state_fixture();
        let at = "2026-07-24T00:00:00.000Z";
        let stored_human = "2021-01-01T00:00:00.000Z";
        conn.execute(
            "INSERT INTO projection_threads \
             (thread_id, project_id, title, model_selection_json, created_at, updated_at, \
              latest_user_message_at, latest_human_message_at) \
             VALUES ('thread-1', 'project-1', 'Thread', \
               '{\"provider\":\"codex\",\"model\":\"gpt-5\"}', ?1, ?1, \
               '2020-01-01T00:00:00.000Z', ?2)",
            rusqlite::params![at, stored_human],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_thread_messages \
             (message_id, thread_id, role, text, is_streaming, created_at, updated_at, \
              source, dispatch_origin) \
             VALUES ('m-1', 'thread-1', 'user', 'hello', 0, ?1, ?2, 'native', 'user')",
            rusqlite::params!["2026-07-20T00:00:00.000Z", "2026-07-21T00:00:00.000Z"],
        )
        .unwrap();

        let raw_threads = load_threads(&conn, true);
        let raw = raw_threads
            .iter()
            .find(|thread| get(thread, "id").as_str() == Some("thread-1"))
            .unwrap();
        let mut derived = raw.clone();
        apply_derived_thread_summary(&mut derived);
        let detail = to_projected_thread(&derived, true);
        assert_eq!(detail["latestUserMessageAt"], json!("2026-07-20T00:00:00.000Z"));
        assert_eq!(detail["latestHumanMessageAt"], json!(stored_human));

        conn.execute(
            "UPDATE projection_threads SET latest_human_message_at = NULL WHERE thread_id = 'thread-1'",
            [],
        )
        .unwrap();
        let raw_threads = load_threads(&conn, true);
        let raw = raw_threads
            .iter()
            .find(|thread| get(thread, "id").as_str() == Some("thread-1"))
            .unwrap();
        let shell = to_thread_shell(raw);
        assert!(shell["latestHumanMessageAt"].is_null());
        let mut derived = raw.clone();
        apply_derived_thread_summary(&mut derived);
        let detail = to_projected_thread(&derived, true);
        assert!(detail["latestHumanMessageAt"].is_null());
    }

    #[test]
    fn read_model_fence_preserves_historical_turn_lifecycle_timestamps() {
        let conn = state_fixture();
        let base = "2026-09-10T00:00:00.000Z";
        conn.execute(
            "INSERT INTO projection_projects \
             (project_id, title, workspace_root, scripts_json, created_at, updated_at) \
             VALUES ('latest-project', 'Latest', '/tmp/latest', '[]', ?1, ?1)",
            rusqlite::params![base],
        )
        .unwrap();
        for (thread_id, latest_turn_id) in
            [("latest-a", Some("turn-old")), ("latest-b", None)]
        {
            conn.execute(
                "INSERT INTO projection_threads \
                 (thread_id, project_id, title, model_selection_json, latest_turn_id, \
                  created_at, updated_at) \
                 VALUES (?1, 'latest-project', ?1, \
                   '{\"provider\":\"pi\",\"model\":\"openai/gpt-4o\"}', ?2, ?3, ?3)",
                rusqlite::params![thread_id, latest_turn_id, base],
            )
            .unwrap();
        }
        let insert_turn = |thread: &str,
                           turn: &str,
                           state: &str,
                           requested_at: &str,
                           completed_at: Option<&str>| {
            conn.execute(
                "INSERT INTO projection_turns \
                 (thread_id, turn_id, state, requested_at, completed_at, checkpoint_files_json) \
                 VALUES (?1, ?2, ?3, ?4, ?5, '[]')",
                rusqlite::params![thread, turn, state, requested_at, completed_at],
            )
            .unwrap();
        };
        insert_turn(
            "latest-a",
            "turn-old",
            "completed",
            "2026-09-10T00:00:01.000Z",
            Some("2026-09-10T00:00:09.000Z"),
        );
        insert_turn(
            "latest-a",
            "turn-a",
            "completed",
            "2026-09-10T00:00:02.000Z",
            None,
        );
        insert_turn(
            "latest-a",
            "turn-z",
            "running",
            "2026-09-10T00:00:02.000Z",
            None,
        );
        insert_turn(
            "latest-b",
            "turn-old",
            "completed",
            "2026-09-10T00:00:03.000Z",
            None,
        );

        let model = read_model(&conn).unwrap();
        let thread = |id: &str| {
            model["threads"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| get(row, "id").as_str() == Some(id))
                .unwrap()
        };
        assert_eq!(thread("latest-a")["latestTurn"]["turnId"], json!("turn-z"));
        assert_eq!(thread("latest-b")["latestTurn"]["turnId"], json!("turn-old"));
        assert_eq!(model["updatedAt"], json!("2026-09-10T00:00:09.000Z"));

        let history = turn_history_updated_at(&conn);
        assert_eq!(history.as_deref(), Some("2026-09-10T00:00:09.000Z"));
        assert_eq!(
            shell_updated_at(&model, None, history.as_deref()),
            "2026-09-10T00:00:09.000Z"
        );

        conn.execute(
            "INSERT INTO projection_threads \
             (thread_id, project_id, title, model_selection_json, created_at, updated_at, deleted_at) \
             VALUES ('deleted-thread', 'latest-project', 'Deleted', \
               '{\"provider\":\"pi\",\"model\":\"openai/gpt-4o\"}', ?1, ?1, ?1)",
            rusqlite::params![base],
        )
        .unwrap();
        insert_turn(
            "deleted-thread",
            "turn-deleted",
            "completed",
            "2026-09-10T00:00:04.000Z",
            Some("2026-09-10T00:00:12.000Z"),
        );
        assert_eq!(
            turn_history_updated_at(&conn).as_deref(),
            Some("2026-09-10T00:00:12.000Z")
        );
        assert_eq!(
            read_model(&conn).unwrap()["updatedAt"],
            json!("2026-09-10T00:00:12.000Z")
        );

        conn.execute(
            "UPDATE projection_threads SET deleted_at = ?1 WHERE thread_id <> 'deleted-thread'",
            rusqlite::params![base],
        )
        .unwrap();
        assert_eq!(turn_history_updated_at(&conn), None);
        assert_eq!(read_model(&conn).unwrap()["updatedAt"], json!(base));
    }

    #[test]
    fn snapshot_sequence_is_minimum_required_cursor_or_zero_when_empty() {
        assert_eq!(compute_snapshot_sequence(&[]).unwrap(), 0);

        let rows = |pairs: &[(&str, i64)]| -> Vec<(String, i64)> {
            pairs
                .iter()
                .map(|(projector, sequence)| ((*projector).to_string(), *sequence))
                .collect()
        };
        // A stalled required projector lowers the fence; metadata cursors never raise it.
        assert_eq!(
            compute_snapshot_sequence(&rows(&[
                ("projection.hot", 42),
                ("projection.thread-shell-summaries", 7),
                ("projection.threads", 99),
            ]))
            .unwrap(),
            7
        );
        assert_eq!(
            compute_snapshot_sequence(&rows(&[
                ("projection.hot", 7),
                ("projection.thread-shell-summaries", 42),
            ]))
            .unwrap(),
            7
        );
    }

    #[test]
    fn snapshot_sequence_rejects_non_empty_state_missing_a_required_cursor() {
        let missing_hot = compute_snapshot_sequence(&[
            ("projection.threads".to_string(), 12),
            ("projection.thread-shell-summaries".to_string(), 953_667),
        ])
        .unwrap_err();
        assert_eq!(
            missing_hot.missing_projectors,
            vec!["projection.hot".to_string()]
        );
        assert_eq!(
            missing_hot.known_projectors,
            vec![
                "projection.threads".to_string(),
                "projection.thread-shell-summaries".to_string()
            ]
        );
        let ws_err = missing_hot.into_ws_err();
        assert_eq!(ws_err.1, Some("ORCHESTRATION_PROJECTION_STATE_INCOMPLETE"));
        assert_eq!(
            ws_err.0,
            "Projection state is incomplete: missing cursor rows for projection.hot \
             (present: projection.threads, projection.thread-shell-summaries). \
             The snapshot sequence cannot be derived; restart the server so the \
             projection bootstrap can rebuild the missing cursors, or run repair local state."
        );

        let missing_shell = compute_snapshot_sequence(&[("projection.hot".to_string(), 5)])
            .unwrap_err();
        assert_eq!(
            missing_shell.missing_projectors,
            vec!["projection.thread-shell-summaries".to_string()]
        );
        assert_eq!(
            missing_shell.known_projectors,
            vec!["projection.hot".to_string()]
        );

        let both_missing = compute_snapshot_sequence(&[("projection.projects".to_string(), 3)])
            .unwrap_err();
        assert_eq!(
            both_missing.missing_projectors,
            vec![
                "projection.hot".to_string(),
                "projection.thread-shell-summaries".to_string()
            ]
        );
        assert!(both_missing.message().contains("(present: projection.projects)"));
    }

    #[test]
    fn snapshot_read_paths_propagate_incomplete_projection_state() {
        let conn = state_fixture();
        seed_live_and_deleted_threads(&conn);
        conn.execute(
            "INSERT INTO projection_state (projector, last_applied_sequence, updated_at) \
             VALUES ('projection.hot', 9, '2026-07-24T00:00:00.000Z')",
            [],
        )
        .unwrap();

        let sequence_err = snapshot_sequence(&conn).unwrap_err();
        assert_eq!(
            sequence_err.1,
            Some("ORCHESTRATION_PROJECTION_STATE_INCOMPLETE")
        );
        assert!(sequence_err.0.contains("projection.thread-shell-summaries"));

        assert!(read_model(&conn).is_err());
        assert!(build_shell_snapshot(&conn, true).is_err());
        // Missing/deleted threads still resolve to null before the fence is derived.
        assert!(thread_detail_snapshot(&conn, "thread-deleted").unwrap().is_null());
        assert!(thread_detail_snapshot(&conn, "thread-missing").unwrap().is_null());
        let detail_err = thread_detail_snapshot(&conn, "thread-live").unwrap_err();
        assert_eq!(
            detail_err.1,
            Some("ORCHESTRATION_PROJECTION_STATE_INCOMPLETE")
        );

        // Once both required cursors exist the fence is the lower cursor.
        conn.execute_batch(
            "INSERT OR REPLACE INTO projection_state (projector, last_applied_sequence, updated_at) \
             VALUES \
               ('projection.hot', 9, '2026-07-24T00:00:00.000Z'), \
               ('projection.thread-shell-summaries', 4, '2026-07-24T00:00:00.000Z');",
        )
        .unwrap();
        assert_eq!(snapshot_sequence(&conn).unwrap(), 4);
        let detail = thread_detail_snapshot(&conn, "thread-live").unwrap();
        assert_eq!(detail["snapshotSequence"], json!(4));
    }
}
