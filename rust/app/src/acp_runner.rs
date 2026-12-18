//! Provider runtime: drives a real agent session over ACP (Agent Client
//! Protocol, JSON-RPC on stdio). The transport and turn machinery are shared
//! across ACP-capable providers; provider-specific support supplies the binary,
//! arguments and environment needed to launch its agent process.
//!
//! A turn lives on a dedicated std::thread: spawn the provider ACP command,
//! initialize,
//! session/new (or session/load when the thread already has a provider
//! session), session/prompt, then translate `session/update` notifications
//! into orchestration events and projection writes until the prompt resolves.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::process_command::{executable_on_path, is_executable_file, resolve_executable_on_path};
#[cfg(windows)]
use crate::process_command::{
    parse_provider_windows_path_extensions, provider_executable_file_with_extensions,
};
use crate::orchestration_engine::{open_state_rw, uuid_v4};
use crate::todo::{WsErr, iso_now_ms};

pub(crate) fn err(msg: impl Into<String>) -> WsErr {
    WsErr(msg.into(), None)
}

/// Adopt the durable pending turn-start row projected when the command was
/// accepted, falling back to a direct insert for older databases and hidden
/// continuation turns that have no pending row. Adoption preserves the original
/// `requested_at` and `pending_message_id`, which are the transcript's link
/// back to the user message.
pub(crate) fn adopt_or_insert_turn(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
    message_id: &str,
    assistant_message_id: &str,
    now: &str,
) -> Result<PendingPlan, WsErr> {
    if let Some(root) = crate::checkpointing::workspace(conn, thread_id)
        && let Err(error) = crate::checkpointing::capture_turn_start_baseline(
            thread_id, turn_id, std::path::Path::new(&root),
        )
    {
        eprintln!("turn-start checkpoint baseline failed: {}", error.0);
    }
    let adopted = conn
        .query_row(
            "UPDATE projection_turns \
             SET turn_id = ?2, assistant_message_id = ?4, state = 'running', started_at = ?5 \
             WHERE rowid = ( \
               SELECT rowid FROM projection_turns \
               WHERE thread_id = ?1 AND turn_id IS NULL AND state = 'pending' \
                 AND pending_message_id = ?3 \
               ORDER BY requested_at DESC, rowid DESC LIMIT 1 \
             ) RETURNING source_proposed_plan_thread_id, source_proposed_plan_id",
            params![thread_id, turn_id, message_id, assistant_message_id, now],
            |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()
        .map_err(|e| err(format!("adopt pending turn: {e}")))?;
    if let Some((source, plan)) = adopted {
        return Ok(PendingPlan(source.zip(plan)));
    }
    conn.execute(
        "INSERT INTO projection_turns \
         (thread_id, turn_id, pending_message_id, assistant_message_id, state, \
          requested_at, started_at, checkpoint_files_json) \
         VALUES (?1, ?2, ?3, ?4, 'running', ?5, ?5, '[]')",
        params![thread_id, turn_id, message_id, assistant_message_id, now],
    )
    .map_err(|e| err(format!("insert turn: {e}")))?;
    Ok(PendingPlan(None))
}

// Local turn creation precedes provider admission and can still be rejected.
// Consume the source once, on the first acknowledgement from the provider.
pub(crate) struct PendingPlan(Option<(String, String)>);

impl PendingPlan {
    pub(crate) fn started(&mut self, conn: &Connection, target: &str) {
        if let Some((source, id)) = self.0.take() {
            if let Err(error) = mark_plan_started(conn, &source, &id, target, &iso_now_ms()) {
                eprintln!("mark proposed plan implemented: {error}");
            }
        }
    }
}

fn mark_plan_started(
    conn: &Connection,
    source: &str,
    plan: &str,
    target: &str,
    now: &str,
) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    let changed = tx.execute(
        "UPDATE projection_thread_proposed_plans SET implemented_at = ?3, \
         implementation_thread_id = ?4, updated_at = ?3 \
         WHERE thread_id = ?1 AND plan_id = ?2 AND implemented_at IS NULL",
        params![source, plan, now, target],
    )?;
    if changed > 0 {
        tx.execute(
            "UPDATE projection_threads SET has_actionable_proposed_plan = COALESCE(( \
             SELECT implemented_at IS NULL FROM projection_thread_proposed_plans \
             WHERE thread_id = ?1 ORDER BY turn_id = (SELECT latest_turn_id \
             FROM projection_threads WHERE thread_id = ?1) DESC, \
             updated_at DESC, plan_id DESC LIMIT 1), 0) WHERE thread_id = ?1",
            params![source],
        )?;
    }
    tx.commit()
}

struct RunningTurn {
    stdin: Arc<Mutex<ChildStdin>>,
    session_id: String,
    cancelled: Arc<AtomicBool>,
    interaction_mode: String,
}

static RUNNING: LazyLock<Mutex<HashMap<String, RunningTurn>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static TURN_USAGE: LazyLock<Mutex<HashMap<String, Value>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static MID_TURN_PROMPTS: LazyLock<Mutex<HashMap<String, bool>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static DEVIN_PLAN_PATHS: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn devin_supports_mid_turn_prompts(initialize_result: &Value) -> bool {
    initialize_result
        .get("agentCapabilities")
        .and_then(|capabilities| capabilities.get("_meta"))
        .and_then(|meta| meta.get("cognition.ai/midTurnPrompts"))
        .and_then(Value::as_bool)
        == Some(true)
}

fn devin_plan_file_path_from_session_meta(session_setup: &Value) -> Option<String> {
    let path = session_setup
        .get("_meta")
        .and_then(|meta| meta.get("cognition.ai/planFilePath"))
        .and_then(Value::as_str)?
        .trim();
    let candidate = std::path::Path::new(path);
    let name = candidate.file_name()?.to_str()?;
    if (candidate.is_absolute() || path.starts_with('/'))
        && name.starts_with("plan-")
        && name.ends_with(".md")
    {
        Some(path.to_string())
    } else {
        None
    }
}

fn read_devin_plan_file(path: &str) -> Option<String> {
    let file = std::fs::canonicalize(path).ok()?;
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from)?;
    let plans = std::fs::canonicalize(home.join(".devin").join("plans")).ok()?;
    if !file.starts_with(plans) {
        return None;
    }
    let metadata = std::fs::metadata(&file).ok()?;
    if !metadata.is_file() || metadata.len() > 512 * 1024 {
        return None;
    }
    let text = std::fs::read_to_string(file).ok()?;
    (!text.trim().is_empty()).then_some(text)
}

pub(crate) fn extract_proposed_plan_markdown(text: &str) -> Option<String> {
    let start = text.find("<proposed_plan>")? + "<proposed_plan>".len();
    let end = text[start..].find("</proposed_plan>")? + start;
    let plan = text[start..end].trim();
    (!plan.is_empty()).then_some(plan.to_string())
}

fn write_acp_line(stdin: &Arc<Mutex<ChildStdin>>, value: &Value) -> Result<(), WsErr> {
    let mut stream = stdin.lock().map_err(|_| err("acp stdin lock"))?;
    stream
        .write_all(value.to_string().as_bytes())
        .and_then(|_| stream.write_all(b"\n"))
        .and_then(|_| stream.flush())
        .map_err(|e| err(format!("acp write: {e}")))
}

/// Devin advertises `cognition.ai/midTurnPrompts` when a second session/prompt
/// may continue the active turn. Write that prompt without waiting for its
/// response: the original turn's streaming reader owns stdout and ignores the
/// steering acknowledgement.
pub fn steer_turn(thread_id: &str, text: &str) -> bool {
    if text.trim().is_empty()
        || MID_TURN_PROMPTS
            .lock()
            .ok()
            .and_then(|map| map.get(thread_id).copied())
            != Some(true)
    {
        return false;
    }
    let (stdin, session_id, interaction_mode) = match RUNNING.lock() {
        Ok(map) => match map.get(thread_id) {
            Some(rt) => (
                rt.stdin.clone(),
                rt.session_id.clone(),
                rt.interaction_mode.clone(),
            ),
            None => return false,
        },
        Err(_) => return false,
    };
    let mode = if interaction_mode == "plan" {
        "plan"
    } else {
        "agent"
    };
    let id = -(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(1)
        .max(1));
    write_acp_line(
        &stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{"type":"text","text":text}],
                "_meta": {"mode": mode},
            }
        }),
    )
    .is_ok()
}

/// Whether a Devin turn is currently live for the thread.
pub fn drop_thread_resources(thread_id: &str) {
    if let Ok(conn) = open_state_rw() {
        let attachments_dir = crate::provider_attachments::attachments_dir();
        let _ = settle_late_acp_assistants_for_thread(&conn, thread_id, &attachments_dir);
    }
    clear_late_acp_assistants_for_thread(thread_id);
    let parked = if let Ok(mut parked_map) = PARKED.lock() {
        parked_map.remove(thread_id)
    } else {
        None
    };
    if let Some(parked) = parked {
        let lifecycle_generation = parked.lifecycle_generation.clone();
        drop_parked(parked);
        crate::parked_lru::unregister(thread_id);
        if let Some(lifecycle_generation) = lifecycle_generation.as_deref()
            && let Ok(conn) = open_state_rw()
        {
            crate::orchestration_engine::provider_session_exited(
                &conn,
                thread_id,
                Some(lifecycle_generation),
                &iso_now_ms(),
            );
        }
    }
}

/// Stop every parked provider process when the host shuts down. Parked
/// processes are in-memory only; leaving them behind would keep provider
/// sessions and local servers alive after Synara can no longer control them.
pub fn drop_all_resources() {
    settle_all_late_acp_assistants_for_exit();
    let parked = if let Ok(mut parked_map) = PARKED.lock() {
        parked_map
            .drain()
            .map(|(_, parked)| parked)
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    for parked in parked {
        drop_parked(parked);
    }
}

pub fn has_running_turn(thread_id: &str) -> bool {
    RUNNING
        .lock()
        .ok()
        .map(|m| m.contains_key(thread_id))
        .unwrap_or(false)
}

/// Append one event row (actor `provider`, no command receipt) so the
/// subscribeThread poller picks it up and clients refetch the snapshot.
pub(crate) fn append_event(
    conn: &Connection,
    thread_id: &str,
    event_type: &str,
    occurred_at: &str,
    payload: Value,
) -> Result<(), WsErr> {
    append_event_with_command(conn, thread_id, event_type, occurred_at, payload, None)?;
    crate::orchestration_reads::notify_domain_event();
    Ok(())
}

fn append_event_with_command(
    conn: &Connection,
    thread_id: &str,
    event_type: &str,
    occurred_at: &str,
    payload: Value,
    command_id: Option<&str>,
) -> Result<i64, WsErr> {
    let stream_version: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(stream_version), 0) + 1 \
             FROM orchestration_events WHERE aggregate_kind = 'thread' AND stream_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .map_err(|e| err(e.to_string()))?;
    conn.execute(
        "INSERT INTO orchestration_events \
         (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, \
          command_id, causation_event_id, correlation_id, actor_kind, payload_json, metadata_json) \
         VALUES (?1, 'thread', ?2, ?3, ?4, ?5, ?6, NULL, NULL, 'provider', ?7, ?8)",
        params![
            uuid_v4(),
            thread_id,
            stream_version,
            event_type,
            occurred_at,
            command_id,
            payload.to_string(),
            crate::orchestration_engine::persisted_metadata_json(None),
        ],
    )
    .map_err(|e| err(format!("append {event_type}: {e}")))?;
    let event_sequence = conn.last_insert_rowid();
    // Provider runners write the projection rows directly before journaling the
    // event. Advance every required snapshot cursor together so the shell
    // snapshot fence (the minimum required projector cursor) moves with the
    // change; otherwise live session/turn transitions never reach the shell
    // list until an unrelated client command rebuilds it. Only shell-visible
    // projection changes invalidate: per-delta messages and activity rows are
    // already served by subscribeThread and would make the shared shell
    // snapshot rebuild continuously during streaming.
    let invalidates_shell = match event_type {
        "thread.session-set" | "thread.turn-interrupted" | "thread.pending-interactions-settled" => {
            true
        }
        "thread.message-sent" => payload
            .get("streaming")
            .and_then(Value::as_bool)
            .is_some_and(|streaming| !streaming),
        _ => false,
    };
    if invalidates_shell {
        for projector in crate::orchestration_snapshot::REQUIRED_SNAPSHOT_PROJECTORS {
            conn.execute(
                "INSERT OR REPLACE INTO projection_state \
                 (projector, last_applied_sequence, updated_at) \
                 VALUES (?1, ?2, ?3)",
                params![*projector, event_sequence, occurred_at],
            )
            .map_err(|e| err(format!("shell snapshot invalidation: {e}")))?;
        }
    }
    Ok(event_sequence)
}

pub(crate) fn session_set_event(
    conn: &Connection,
    thread_id: &str,
    session: &Value,
) -> Result<(), WsErr> {
    append_event(
        conn,
        thread_id,
        "thread.session-set",
        &iso_now_ms(),
        json!({"threadId": thread_id, "session": session}),
    )
}

pub(crate) fn set_session(
    conn: &Connection,
    thread_id: &str,
    status: &str,
    active_turn: Option<&str>,
    last_error: Option<&str>,
    provider_session_id: Option<&str>,
) -> Result<(), WsErr> {
    let now = iso_now_ms();
    conn.execute(
        "INSERT OR IGNORE INTO projection_thread_sessions \
         (thread_id, status, updated_at, runtime_mode) VALUES (?1, ?2, ?3, 'full-access')",
        params![thread_id, status, now],
    )
    .map_err(|e| err(format!("session projection insert: {e}")))?;
    let mut v: Vec<rusqlite::types::Value> = vec![
        rusqlite::types::Value::Text(status.into()),
        rusqlite::types::Value::Text(now.clone()),
        rusqlite::types::Value::Text(thread_id.into()),
    ];
    let mut sets = String::from("status = ?1, updated_at = ?2, last_activity_at = ?2");
    if let Some(t) = active_turn {
        sets.push_str(&format!(", active_turn_id = ?{}", v.len() + 1));
        v.push(if t.is_empty() {
            rusqlite::types::Value::Null
        } else {
            rusqlite::types::Value::Text(t.into())
        });
    }
    if let Some(e) = last_error {
        sets.push_str(&format!(", last_error = ?{}", v.len() + 1));
        v.push(rusqlite::types::Value::Text(e.into()));
    }
    if let Some(s) = provider_session_id {
        sets.push_str(&format!(
            ", provider_session_id = ?{}, provider_thread_id = ?{}",
            v.len() + 1,
            v.len() + 2
        ));
        v.push(rusqlite::types::Value::Text(s.into()));
        v.push(rusqlite::types::Value::Text(s.into()));
    }
    let refs: Vec<&dyn rusqlite::ToSql> = v.iter().map(|x| x as _).collect();
    conn.execute(
        &format!("UPDATE projection_thread_sessions SET {sets} WHERE thread_id = ?3"),
        refs.as_slice(),
    )
    .map_err(|e| err(format!("session projection: {e}")))?;
    Ok(())
}

pub(crate) fn set_turn_state(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
    state: &str,
    completed: bool,
) -> Result<(), WsErr> {
    let now = iso_now_ms();
    let format_context = if completed {
        let workspace = crate::checkpointing::workspace(conn, thread_id);
        let started_at: Option<String> = conn
            .query_row(
                "SELECT started_at FROM projection_turns WHERE thread_id = ?1 AND turn_id = ?2",
                params![thread_id, turn_id],
                |row| row.get(0),
            )
            .ok();
        workspace.and_then(|root| {
            started_at
                .and_then(|started| crate::orchestration_engine::iso_ms(&started))
                .map(|since| (PathBuf::from(root), since))
        })
    } else {
        None
    };
    conn.execute(
        "UPDATE projection_turns SET state = ?3, completed_at = ?4 \
         WHERE thread_id = ?1 AND turn_id = ?2",
        params![
            thread_id,
            turn_id,
            state,
            if completed { now.as_str() } else { "" }
        ],
    )
    .map_err(|e| err(format!("turn projection: {e}")))?;
    conn.execute(
        "UPDATE projection_thread_messages SET is_streaming = 0, updated_at = ?3 \
         WHERE thread_id = ?1 AND turn_id = ?2",
        params![thread_id, turn_id, now],
    )
    .map_err(|e| err(format!("message settle: {e}")))?;
    if let Some((root, since)) = format_context {
        crate::turn_format::spawn_after_turn(root.clone(), since);
        // Capture the post-turn workspace checkpoint (upstream CheckpointStore
        // capture trigger) so turn diffs and revert have a real anchor.
        if state == "completed" {
            // Codex and Claude capture synchronously before releasing the session.
            let provider = conn.query_row(
                "SELECT provider_name FROM projection_thread_sessions WHERE thread_id=?1",
                params![thread_id], |row| row.get::<_,String>(0),
            ).ok();
            if !matches!(provider.as_deref(), Some("codex" | "claudeAgent")) {
                crate::checkpointing::spawn_capture(thread_id.to_string(), turn_id.to_string(), root);
            }
            crate::thread_git_metadata::spawn_capture(thread_id.to_string());
            crate::hub_outputs::capture_outputs(thread_id, turn_id);
        }
    }
    Ok(())
}

/// One assistant text segment recorded between row-making provider events.
/// Mirrors upstream `dispatchFinalAssistantTextSegments` segment metadata:
/// the final flush either fans these out as individual deltas (preserving
/// timeline interleaving) or collapses to one delta when the buffer spilled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AssistantTextSegment {
    pub(crate) text: String,
    pub(crate) started_at: Option<String>,
    pub(crate) sequence: Option<i64>,
}

/// Inputs for `finalize_assistant_message`, mirroring upstream
/// `finalizeAssistantMessage` (buffered text, fallback text, async questions,
/// and the buffered segment list).
pub(crate) struct FinalizeAssistantMessageInput<'a> {
    pub(crate) thread_id: &'a str,
    pub(crate) message_id: &'a str,
    pub(crate) turn_id: &'a str,
    pub(crate) buffered_text: &'a str,
    pub(crate) fallback_text: Option<&'a str>,
    pub(crate) async_questions: Option<&'a Value>,
    pub(crate) segments: &'a [AssistantTextSegment],
    pub(crate) segments_spilled: bool,
    pub(crate) attachments_dir: &'a std::path::Path,
}

fn has_renderable_assistant_text(text: &str) -> bool {
    !text.trim().is_empty()
}

fn assistant_message_exists(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
) -> Result<bool, WsErr> {
    conn.query_row(
        "SELECT 1 FROM projection_thread_messages \
         WHERE thread_id = ?1 AND message_id = ?2",
        params![thread_id, message_id],
        |_| Ok(()),
    )
    .optional()
    .map(|row| row.is_some())
    .map_err(|e| err(format!("assistant message lookup: {e}")))
}

/// Monotonic provider-runtime sequence shared by provider runners. Mirrors the
/// upstream `provider_runtime_events.sequence` journal ordering: one strictly
/// increasing value per provider event, independent of the message or thread
/// stream it belongs to. Seeded once from the persisted journal so it never
/// falls behind forensics rows written by other providers.
static PROVIDER_RUNTIME_SEQUENCE: AtomicI64 = AtomicI64::new(0);

pub(crate) fn next_provider_runtime_sequence() -> i64 {
    static SEEDED: AtomicBool = AtomicBool::new(false);
    if !SEEDED.swap(true, Ordering::SeqCst) {
        if let Ok(conn) = open_state_rw() {
            if let Ok(max) = conn.query_row(
                "SELECT COALESCE(MAX(sequence), 0) FROM provider_runtime_events",
                [],
                |row| row.get::<_, i64>(0),
            ) {
                PROVIDER_RUNTIME_SEQUENCE.fetch_max(max, Ordering::SeqCst);
            }
        }
    }
    PROVIDER_RUNTIME_SEQUENCE.fetch_add(1, Ordering::SeqCst) + 1
}

/// Append one streaming assistant delta with optional segment boundaries. The
/// event payload mirrors upstream `thread.message.assistant.delta`.
fn append_assistant_streaming_delta(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
    turn_id: &str,
    delta: &str,
    segment_started_at: Option<&str>,
    segment_sequence: Option<i64>,
    created_at: &str,
) -> Result<(), WsErr> {
    let tx = conn.unchecked_transaction().map_err(|e| err(e.to_string()))?;
    // Native runners materialize the message body directly. Keep its timeline
    // segments in the same transaction so snapshots and replay agree.
    if let Some(sequence) = segment_sequence {
        tx.execute(
            "INSERT INTO message_text_segments
             (thread_id, message_id, sequence, started_at, ended_at, text)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(thread_id, message_id, sequence) DO UPDATE SET
             text = message_text_segments.text || excluded.text, ended_at = excluded.ended_at",
            params![thread_id, message_id, sequence, segment_started_at.unwrap_or(created_at), created_at, delta],
        )
    } else {
        tx.execute(
            "UPDATE message_text_segments SET text = text || ?3, ended_at = ?4
             WHERE thread_id = ?1 AND message_id = ?2 AND sequence = (
               SELECT MAX(sequence) FROM message_text_segments WHERE thread_id = ?1 AND message_id = ?2
             )",
            params![thread_id, message_id, delta, created_at],
        )
    }
    .map_err(|e| err(format!("assistant segment: {e}")))?;
    tx.execute(
        "INSERT INTO projection_thread_messages \
         (message_id, thread_id, turn_id, role, text, is_streaming, created_at, updated_at, \
          attachments_json, source, starts_new_turn) \
         VALUES (?1, ?2, ?3, 'assistant', ?4, 1, ?5, ?5, '[]', 'native', 0) \
         ON CONFLICT(thread_id, message_id) DO UPDATE SET \
          text = projection_thread_messages.text || excluded.text, \
          is_streaming = 1, \
          updated_at = excluded.updated_at",
        params![message_id, thread_id, turn_id, delta, created_at],
    )
    .map_err(|e| err(format!("assistant message: {e}")))?;
    let mut payload = json!({
        "threadId": thread_id,
        "messageId": message_id,
        "role": "assistant",
        "text": delta,
        "turnId": turn_id,
        "streaming": true,
        "source": "native",
        "createdAt": created_at,
        "updatedAt": created_at,
    });
    if let Some(started_at) = segment_started_at {
        payload["segmentStartedAt"] = json!(started_at);
    }
    if let Some(sequence) = segment_sequence {
        payload["segmentSequence"] = json!(sequence);
    }
    // A warm reader can finish its poll before commit and miss the wakeup.
    append_event_with_command(
        &tx,
        thread_id,
        "thread.message-sent",
        created_at,
        payload,
        None,
    )?;
    tx.commit().map_err(|e| err(e.to_string()))?;
    crate::orchestration_reads::notify_domain_event();
    Ok(())
}

/// Port of upstream `dispatchFinalAssistantTextSegments`. Multiple buffered
/// segments fan out as their own streaming deltas (carrying their boundary
/// timestamps/sequences) only when the buffer did not spill; otherwise a
/// single delta carries the full text.
fn dispatch_final_assistant_text_segments(
    conn: &Connection,
    input: &FinalizeAssistantMessageInput<'_>,
    text: &str,
    created_at: &str,
) -> Result<(), WsErr> {
    if input.segments.len() > 1 && !input.segments_spilled {
        for segment in input.segments {
            append_assistant_streaming_delta(
                conn,
                input.thread_id,
                input.message_id,
                input.turn_id,
                &segment.text,
                segment.started_at.as_deref(),
                segment.sequence,
                created_at,
            )?;
        }
        return Ok(());
    }
    let first = if input.segments_spilled {
        None
    } else {
        input.segments.first()
    };
    append_assistant_streaming_delta(
        conn,
        input.thread_id,
        input.message_id,
        input.turn_id,
        text,
        first.and_then(|segment| segment.started_at.as_deref()),
        first.and_then(|segment| segment.sequence),
        created_at,
    )
}

/// Port of upstream `finalizeAssistantMessage`: choose buffered text, then a
/// trimmed-non-empty fallback, then empty; dispatch the final delta segments
/// when renderable; skip creating an empty row when there is no existing
/// message and no async user-input payload; otherwise complete the message.
/// Returns `true` when the message completed and `false` when an empty
/// completion was skipped.
fn finalize_assistant_message_with_command(
    conn: &Connection,
    input: &FinalizeAssistantMessageInput<'_>,
    completion_command_id: Option<&str>,
) -> Result<bool, WsErr> {
    let text = if !input.buffered_text.is_empty() {
        input.buffered_text
    } else if input
        .fallback_text
        .is_some_and(|fallback| !fallback.trim().is_empty())
    {
        input.fallback_text.unwrap_or("")
    } else {
        ""
    };
    let async_questions = input.async_questions.filter(|value| !value.is_null());
    let now = iso_now_ms();
    if has_renderable_assistant_text(text) {
        dispatch_final_assistant_text_segments(conn, input, text, &now)?;
    } else if async_questions.is_none()
        && !assistant_message_exists(conn, input.thread_id, input.message_id)?
    {
        // Nothing streamed and nothing to say: completing would create an
        // empty "(empty response)" row for a message that never existed.
        return Ok(false);
    }
    complete_assistant_message_with_options(
        conn,
        input.thread_id,
        input.message_id,
        input.turn_id,
        "",
        async_questions,
        Some(&now),
        input.attachments_dir,
        completion_command_id,
    )?;
    Ok(true)
}

pub(crate) fn finalize_assistant_message(
    conn: &Connection,
    input: &FinalizeAssistantMessageInput<'_>,
) -> Result<bool, WsErr> {
    finalize_assistant_message_with_command(conn, input, None)
}

fn late_assistant_completion_command_id(
    thread_id: &str,
    turn_id: &str,
    message_id: &str,
    sequence: Option<i64>,
) -> String {
    format!(
        "provider:{thread_id}:{turn_id}:assistant-complete-late:{message_id}:{}",
        sequence.unwrap_or(0)
    )
}

/// An assistant delta observed after the turn's terminal event already
/// finalized its message. Upstream re-settles the known finalized row with the
/// delta instead of reopening it as streaming; a fresh row (the earlier empty
/// completion created none) is written settled with the delta.
fn append_late_settled_assistant_delta(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
    turn_id: &str,
    delta: &str,
    created_at: &str,
) -> Result<(), WsErr> {
    let existing: Option<(String, i64)> = conn
        .query_row(
            "SELECT role, is_streaming FROM projection_thread_messages \
             WHERE thread_id = ?1 AND message_id = ?2",
            params![thread_id, message_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| err(format!("assistant message lookup: {e}")))?;
    match existing {
        Some((role, streaming)) if role == "assistant" && streaming != 0 => {
            return append_assistant_streaming_delta(
                conn,
                thread_id,
                message_id,
                turn_id,
                delta,
                None,
                None,
                created_at,
            );
        }
        Some((role, _)) if role == "assistant" => {
            conn.execute(
                "UPDATE projection_thread_messages \
                 SET text = text || ?3, is_streaming = 0, updated_at = ?4 \
                 WHERE thread_id = ?1 AND message_id = ?2",
                params![thread_id, message_id, delta, created_at],
            )
            .map_err(|e| err(format!("late assistant message: {e}")))?;
        }
        Some(_) => {
            return Err(err("late assistant delta targets a non-assistant message"));
        }
        None => {
            conn.execute(
                "INSERT INTO projection_thread_messages \
                 (message_id, thread_id, turn_id, role, text, is_streaming, created_at, updated_at, \
                  attachments_json, source, starts_new_turn) \
                 VALUES (?1, ?2, ?3, 'assistant', ?4, 0, ?5, ?5, '[]', 'native', 0) \
                 ON CONFLICT(thread_id, message_id) DO UPDATE SET \
                  text = projection_thread_messages.text || excluded.text, \
                  is_streaming = 0, \
                  updated_at = excluded.updated_at",
                params![message_id, thread_id, turn_id, delta, created_at],
            )
            .map_err(|e| err(format!("late assistant message: {e}")))?;
        }
    }
    let full_text: String = conn
        .query_row(
            "SELECT text FROM projection_thread_messages \
             WHERE thread_id = ?1 AND message_id = ?2",
            params![thread_id, message_id],
            |row| row.get(0),
        )
        .map_err(|e| err(format!("late assistant message text: {e}")))?;
    append_event(
        conn,
        thread_id,
        "thread.message-sent",
        created_at,
        json!({
            "threadId": thread_id,
            "messageId": message_id,
            "role": "assistant",
            "text": full_text,
            "turnId": turn_id,
            "streaming": false,
            "source": "native",
            "createdAt": created_at,
            "updatedAt": created_at,
        }),
    )?;
    Ok(())
}

/// Port of upstream `completeAssistantMessage`: snapshot inline assistant
/// images before settling the projection, claim them with the completion
/// command identity, and write the message event + accepted receipt atomically.
pub(crate) fn complete_assistant_message(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
    turn_id: &str,
    delta: &str,
    attachments_dir: &std::path::Path,
) -> Result<(), WsErr> {
    complete_assistant_message_with_options(
        conn,
        thread_id,
        message_id,
        turn_id,
        delta,
        None,
        None,
        attachments_dir,
        None,
    )
}

fn complete_assistant_message_with_options(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
    turn_id: &str,
    delta: &str,
    async_questions: Option<&Value>,
    created_at: Option<&str>,
    attachments_dir: &std::path::Path,
    command_id_override: Option<&str>,
) -> Result<(), WsErr> {
    let now = created_at.map(str::to_string).unwrap_or_else(iso_now_ms);
    let command_id = command_id_override
        .map(str::to_string)
        .unwrap_or_else(|| {
            crate::provider_attachments::assistant_completion_command_id(
                thread_id, turn_id, message_id,
            )
        });
    if crate::provider_attachments::assistant_completion_already_committed(
        conn, &command_id, thread_id, message_id,
    )? {
        return Ok(());
    }
    let existing: Option<(String, i64, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT text, is_streaming, attachments_json, async_user_input_json \
             FROM projection_thread_messages \
             WHERE thread_id = ?1 AND message_id = ?2",
            params![thread_id, message_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(|e| err(format!("assistant message lookup: {e}")))?;
    let finalized_before = existing
        .as_ref()
        .is_some_and(|(_, streaming, _, _)| *streaming == 0);
    let staged_attachments = if finalized_before {
        existing
            .as_ref()
            .and_then(|(_, _, raw, _)| raw.as_deref())
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|value| {
                value.as_array().map(|items| {
                    items
                        .iter()
                        .filter(|item| {
                            item.get("type").and_then(Value::as_str) == Some("image")
                        })
                        .cloned()
                        .collect::<Vec<_>>()
                })
            })
            .filter(|items| !items.is_empty())
    } else {
        crate::provider_attachments::stage_inline_message_images(
            conn,
            thread_id,
            message_id,
            &command_id,
            delta,
            attachments_dir,
        )?
    };
    let async_questions = async_questions.filter(|value| !value.is_null());
    let async_user_input = async_questions.map(|questions| {
        existing
            .as_ref()
            .and_then(|(_, _, _, raw)| raw.as_deref())
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .filter(|value| !value.is_null())
            .unwrap_or_else(|| json!({"questions": questions.clone()}))
    });
    let async_json_sql = async_user_input.as_ref().map(Value::to_string);
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| err(format!("assistant completion transaction: {e}")))?;
    if let Some(attachments) = staged_attachments.as_ref() {
        crate::provider_attachments::claim_assistant_image_attachments(
            &tx,
            &command_id,
            thread_id,
            message_id,
            attachments,
        )?;
    }
    tx.execute(
        "INSERT INTO projection_thread_messages \
         (message_id, thread_id, turn_id, role, text, is_streaming, created_at, updated_at, \
          attachments_json, source, starts_new_turn, async_user_input_json) \
         VALUES (?1, ?2, ?3, 'assistant', ?4, 0, ?5, ?5, '[]', 'native', 0, ?6) \
         ON CONFLICT(thread_id, message_id) DO UPDATE SET \
          is_streaming = 0, \
          updated_at = excluded.updated_at, \
          async_user_input_json = COALESCE( \
            excluded.async_user_input_json, \
            projection_thread_messages.async_user_input_json \
          )",
        params![message_id, thread_id, turn_id, delta, now, async_json_sql],
    )
    .map_err(|e| err(format!("assistant message: {e}")))?;
    if let Some(attachments) = staged_attachments.as_ref() {
        let serialized = serde_json::to_string(attachments).unwrap_or_else(|_| "[]".to_string());
        tx.execute(
            "UPDATE projection_thread_messages SET attachments_json = ?3 \
             WHERE thread_id = ?1 AND message_id = ?2",
            params![thread_id, message_id, serialized],
        )
        .map_err(|e| err(format!("assistant message attachments: {e}")))?;
    }
    let final_text: String = tx
        .query_row(
            "SELECT text FROM projection_thread_messages \
             WHERE thread_id = ?1 AND message_id = ?2",
            params![thread_id, message_id],
            |row| row.get(0),
        )
        .map_err(|e| err(format!("assistant message text: {e}")))?;
    let mut payload = json!({
        "threadId": thread_id,
        "messageId": message_id,
        "role": "assistant",
        "text": final_text,
        "turnId": turn_id,
        "streaming": false,
        "source": "native",
        "createdAt": now,
        "updatedAt": now,
    });
    if let Some(attachments) = staged_attachments.as_ref() {
        payload["attachments"] = json!(attachments);
    }
    if let Some(async_user_input) = async_user_input.as_ref() {
        payload["asyncUserInput"] = async_user_input.clone();
    }
    let sequence = append_event_with_command(
        &tx,
        thread_id,
        "thread.message-sent",
        &now,
        payload,
        Some(&command_id),
    )?;
    let mut command = serde_json::Map::new();
    command.insert("type".into(), json!("thread.message.assistant.complete"));
    command.insert("commandId".into(), json!(command_id));
    command.insert("threadId".into(), json!(thread_id));
    command.insert("messageId".into(), json!(message_id));
    command.insert("turnId".into(), json!(turn_id));
    command.insert("createdAt".into(), json!(now));
    if let Some(attachments) = staged_attachments.as_ref() {
        command.insert("attachments".into(), json!(attachments));
    }
    if let Some(async_questions) = async_questions {
        command.insert("asyncQuestions".into(), async_questions.clone());
    }
    let (fingerprint_version, command_fingerprint) =
        crate::orchestration_engine::fingerprint_orchestration_command(&command);
    tx.execute(
        "INSERT INTO orchestration_command_receipts \
         (command_id, aggregate_kind, aggregate_id, accepted_at, result_sequence, status, error, \
          fingerprint_version, command_fingerprint) \
         VALUES (?1, 'thread', ?2, ?3, ?4, 'accepted', NULL, ?5, ?6)",
        params![
            command_id,
            thread_id,
            now,
            sequence,
            fingerprint_version,
            command_fingerprint
        ],
    )
    .map_err(|e| err(format!("assistant completion receipt: {e}")))?;
    tx.commit()
        .map_err(|e| err(format!("assistant completion commit: {e}")))?;
    crate::orchestration_reads::notify_domain_event();
    Ok(())
}

/// Tracks assistant text for one provider turn. In streaming delivery each
/// flush emits deltas immediately (with boundary metadata); in buffered
/// delivery text is retained and finalized upstream-style: segments fan out on
/// completion, oversized buffers spill as a single delta, and empty answers
/// skip row creation.
struct AssistantTextState {
    buffered_delivery: bool,
    pending: String,
    pending_started_at: Option<String>,
    pending_sequence: Option<i64>,
    buffered_text: String,
    segments: Vec<AssistantTextSegment>,
    segments_spilled: bool,
    has_text: bool,
    split_pending: bool,
    last_sequence: Option<i64>,
    last_started_new_segment: bool,
    finalized: bool,
    buffered_through_sequence: Option<i64>,
    streamed_through_sequence: Option<i64>,
    late_streamed_through_sequence: Option<i64>,
    fallback_applied: bool,
}

fn already_applied(through: Option<i64>, sequence: i64) -> bool {
    through.is_some_and(|applied| sequence <= applied)
}

impl AssistantTextState {
    fn new(buffered_delivery: bool) -> Self {
        Self {
            buffered_delivery,
            pending: String::new(),
            pending_started_at: None,
            pending_sequence: None,
            buffered_text: String::new(),
            segments: Vec::new(),
            segments_spilled: false,
            has_text: false,
            split_pending: false,
            last_sequence: None,
            last_started_new_segment: false,
            finalized: false,
            buffered_through_sequence: None,
            streamed_through_sequence: None,
            late_streamed_through_sequence: None,
            fallback_applied: false,
        }
    }

    /// Queue a text delta carried by the provider event with `sequence`. The
    /// first chunk of a pending run owns the segment's boundary time and
    /// provider-runtime sequence until it is flushed or split.
    fn push_chunk(&mut self, delta: &str, now: &str, sequence: i64) {
        if delta.is_empty() {
            return;
        }
        if self.pending.is_empty() {
            self.pending_started_at = Some(now.to_string());
            self.pending_sequence = Some(sequence);
        }
        self.pending.push_str(delta);
    }

    fn mark_row_boundary(&mut self) {
        if self.has_text {
            self.split_pending = true;
        }
    }

    fn flush_pending(
        &mut self,
        conn: &Connection,
        thread_id: &str,
        message_id: &str,
        turn_id: &str,
    ) -> Result<(), WsErr> {
        if self.pending.is_empty() {
            self.pending_started_at = None;
            self.pending_sequence = None;
            return Ok(());
        }
        let delta = std::mem::take(&mut self.pending);
        let started_at = self.pending_started_at.take().unwrap_or_else(iso_now_ms);
        let sequence = self
            .pending_sequence
            .take()
            .unwrap_or_else(next_provider_runtime_sequence);
        let now = iso_now_ms();
        // Mirrors upstream segmentState: a repeated runtime sequence keeps
        // the first decision, otherwise text after a row-making event or the
        // first text of the message opens a new segment.
        let starts_new_segment = match self.last_sequence {
            Some(last) if last == sequence => self.last_started_new_segment,
            _ => !self.has_text || self.split_pending,
        };
        if self.buffered_delivery {
            // A retried journal row whose buffering already committed must not
            // append its delta again (upstream `bufferedThroughSequence`).
            if !already_applied(self.buffered_through_sequence, sequence) {
                let next_text = format!("{}{}", self.buffered_text, delta);
                if next_text.encode_utf16().count() > 24_000 {
                    // Safety valve: flush the whole buffered text to cap memory and
                    // fall back to a single-delta completion.
                    append_assistant_streaming_delta(
                        conn,
                        thread_id,
                        message_id,
                        turn_id,
                        &next_text,
                        None,
                        None,
                        &now,
                    )?;
                    self.buffered_text.clear();
                    self.segments.clear();
                    self.segments_spilled = true;
                } else {
                    self.buffered_text = next_text;
                    if !self.segments_spilled {
                        if starts_new_segment || self.segments.is_empty() {
                            self.segments.push(AssistantTextSegment {
                                text: delta,
                                started_at: Some(started_at),
                                sequence: Some(sequence),
                            });
                        } else if let Some(tail) = self.segments.last_mut() {
                            tail.text.push_str(&delta);
                        }
                    }
                }
                self.buffered_through_sequence = Some(sequence);
            }
        } else if self.finalized {
            // Late live delivery after the turn terminal event already settled
            // its row: show the text immediately and keep the row settled.
            if !already_applied(self.late_streamed_through_sequence, sequence) {
                append_late_settled_assistant_delta(
                    conn, thread_id, message_id, turn_id, &delta, &now,
                )?;
                self.late_streamed_through_sequence = Some(sequence);
            }
        } else {
            if !already_applied(self.streamed_through_sequence, sequence) {
                let segment_started_at = starts_new_segment.then_some(started_at.as_str());
                let segment_sequence = starts_new_segment.then_some(sequence);
                append_assistant_streaming_delta(
                    conn,
                    thread_id,
                    message_id,
                    turn_id,
                    &delta,
                    segment_started_at,
                    segment_sequence,
                    &now,
                )?;
                self.streamed_through_sequence = Some(sequence);
            }
        }
        self.has_text = true;
        self.split_pending = false;
        self.last_sequence = Some(sequence);
        self.last_started_new_segment = starts_new_segment;
        Ok(())
    }

    fn finish(
        &mut self,
        conn: &Connection,
        thread_id: &str,
        message_id: &str,
        turn_id: &str,
        attachments_dir: &std::path::Path,
        fallback_text: Option<&str>,
    ) -> Result<bool, WsErr> {
        self.flush_pending(conn, thread_id, message_id, turn_id)?;
        let was_finalized = self.finalized;
        let fallback_renderable = fallback_text.is_some_and(|fallback| !fallback.trim().is_empty());
        let has_late_buffered = !self.buffered_text.is_empty()
            || !self.segments.is_empty()
            || self.segments_spilled;
        if was_finalized
            && !has_late_buffered
            && (!fallback_renderable || self.fallback_applied)
        {
            // No late buffered text accumulated since the previous settlement:
            // repeating finish is a no-op (no duplicate completion/fallback).
            return Ok(false);
        }
        let completion_command_id = was_finalized.then(|| {
            late_assistant_completion_command_id(
                thread_id,
                turn_id,
                message_id,
                self.buffered_through_sequence,
            )
        });
        let completed = if self.buffered_delivery {
            finalize_assistant_message_with_command(
                conn,
                &FinalizeAssistantMessageInput {
                    thread_id,
                    message_id,
                    turn_id,
                    buffered_text: &self.buffered_text,
                    fallback_text,
                    async_questions: None,
                    segments: &self.segments,
                    segments_spilled: self.segments_spilled,
                    attachments_dir,
                },
                completion_command_id.as_deref(),
            )
        } else {
            finalize_assistant_message_with_command(
                conn,
                &FinalizeAssistantMessageInput {
                    thread_id,
                    message_id,
                    turn_id,
                    buffered_text: "",
                    fallback_text,
                    async_questions: None,
                    segments: &[],
                    segments_spilled: false,
                    attachments_dir,
                },
                completion_command_id.as_deref(),
            )
        }?;
        if fallback_renderable {
            self.fallback_applied = true;
        }
        self.finalized = true;
        // Drop the settled buffer/segment state so the next late batch starts
        // clean; the sequence watermarks above remain for retry idempotence.
        self.buffered_text.clear();
        self.segments.clear();
        self.segments_spilled = false;
        self.has_text = false;
        self.split_pending = false;
        self.last_sequence = None;
        self.last_started_new_segment = false;
        Ok(completed)
    }

    /// Native steer can change the active turn's delivery mode. Leaving
    /// buffered delivery flushes the held text as streaming deltas (upstream
    /// `flushBufferedAssistantMessagesForTurn`) without finalizing the message.
    fn switch_delivery_mode(
        &mut self,
        conn: &Connection,
        thread_id: &str,
        message_id: &str,
        turn_id: &str,
        attachments_dir: &std::path::Path,
        buffered: bool,
    ) -> Result<bool, WsErr> {
        if self.finalized || self.buffered_delivery == buffered {
            return Ok(false);
        }
        if buffered {
            self.buffered_delivery = true;
            return Ok(false);
        }
        self.flush_pending(conn, thread_id, message_id, turn_id)?;
        let mut flushed = false;
        if has_renderable_assistant_text(&self.buffered_text) {
            let now = iso_now_ms();
            let input = FinalizeAssistantMessageInput {
                thread_id,
                message_id,
                turn_id,
                buffered_text: &self.buffered_text,
                fallback_text: None,
                async_questions: None,
                segments: &self.segments,
                segments_spilled: self.segments_spilled,
                attachments_dir,
            };
            let text = self.buffered_text.clone();
            dispatch_final_assistant_text_segments(conn, &input, &text, &now)?;
            flushed = true;
        }
        self.buffered_text.clear();
        self.segments.clear();
        self.segments_spilled = false;
        self.buffered_delivery = false;
        Ok(flushed)
    }
}

/// Thread-safe owner of one turn's assistant text state. The streaming reader
/// and server-request handlers (`session/request_permission`,
/// `cursor/ask_question`, Codex approval/user-input cards) all need to delimit
/// the same message, so the state lives behind this handle instead of a
/// closure-local value.
pub(crate) struct AssistantTextTracker {
    state: Mutex<AssistantTextState>,
    thread_id: String,
    message_id: String,
    turn_id: String,
}

impl AssistantTextTracker {
    pub(crate) fn new(
        buffered_delivery: bool,
        thread_id: &str,
        message_id: &str,
        turn_id: &str,
    ) -> Self {
        Self {
            state: Mutex::new(AssistantTextState::new(buffered_delivery)),
            thread_id: thread_id.to_string(),
            message_id: message_id.to_string(),
            turn_id: turn_id.to_string(),
        }
    }

    pub(crate) fn push_chunk(&self, delta: &str, now: &str, sequence: i64) {
        if let Ok(mut state) = self.state.lock() {
            state.push_chunk(delta, now, sequence);
        }
    }

    pub(crate) fn mark_row_boundary(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.mark_row_boundary();
        }
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.state
            .lock()
            .map(|state| !state.pending.is_empty())
            .unwrap_or(false)
    }

    pub(crate) fn flush_pending_with_conn(&self, conn: &Connection) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if let Err(e) = state.flush_pending(
            conn,
            &self.thread_id,
            &self.message_id,
            &self.turn_id,
        ) {
            eprintln!("provider assistant flush failed: {}", e.0);
        }
    }

    fn flush_pending(&self) {
        if let Ok(conn) = open_state_rw() {
            self.flush_pending_with_conn(&conn);
        }
    }

    pub(crate) fn flush_as_row_boundary_with_conn(&self, conn: &Connection) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if let Err(e) = state.flush_pending(
            conn,
            &self.thread_id,
            &self.message_id,
            &self.turn_id,
        ) {
            eprintln!("provider assistant flush failed: {}", e.0);
        }
        state.mark_row_boundary();
    }

    /// A server-request UI row (approval card / user-input question) renders
    /// in the timeline like an upstream row-making event: flush the text that
    /// preceded it and open a new segment for text that follows.
    pub(crate) fn flush_as_row_boundary(&self) {
        // The server request itself is a provider-runtime event upstream; let
        // it consume a sequence so following deltas stay strictly ordered.
        let _ = next_provider_runtime_sequence();
        if let Ok(conn) = open_state_rw() {
            self.flush_as_row_boundary_with_conn(&conn);
        } else {
            self.mark_row_boundary();
        }
    }

    pub(crate) fn finish_with_conn_and_fallback(
        &self,
        conn: &Connection,
        attachments_dir: &std::path::Path,
        fallback_text: Option<&str>,
    ) -> Result<bool, WsErr> {
        let mut state = self.state.lock().map_err(|_| err("assistant text lock"))?;
        state.finish(
            conn,
            &self.thread_id,
            &self.message_id,
            &self.turn_id,
            attachments_dir,
            fallback_text,
        )
    }

    pub(crate) fn finish_with_conn(
        &self,
        conn: &Connection,
        attachments_dir: &std::path::Path,
    ) -> Result<bool, WsErr> {
        self.finish_with_conn_and_fallback(conn, attachments_dir, None)
    }

    fn finish(&self) -> Result<bool, WsErr> {
        let conn = open_state_rw()?;
        self.finish_with_conn(&conn, &crate::provider_attachments::attachments_dir())
    }

    pub(crate) fn thread_id(&self) -> &str {
        &self.thread_id
    }

    pub(crate) fn message_id(&self) -> &str {
        &self.message_id
    }

    pub(crate) fn turn_id(&self) -> &str {
        &self.turn_id
    }

    pub(crate) fn switch_delivery_mode_with_conn(
        &self,
        conn: &Connection,
        attachments_dir: &std::path::Path,
        buffered: bool,
    ) -> Result<bool, WsErr> {
        let mut state = self.state.lock().map_err(|_| err("assistant text lock"))?;
        state.switch_delivery_mode(
            conn,
            &self.thread_id,
            &self.message_id,
            &self.turn_id,
            attachments_dir,
            buffered,
        )
    }
}

/// Active assistant trackers registered by the Codex and ACP runners so a
/// native steer can switch the live turn's delivery mode without waiting for
/// another turn lifecycle event.
static ACTIVE_ASSISTANT_TRACKERS: LazyLock<
    Mutex<HashMap<String, Vec<(String, Arc<AssistantTextTracker>)>>>,
> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) struct ActiveAssistantTrackerGuard {
    thread_id: String,
    message_id: String,
}

impl Drop for ActiveAssistantTrackerGuard {
    fn drop(&mut self) {
        let Ok(mut map) = ACTIVE_ASSISTANT_TRACKERS.lock() else {
            return;
        };
        let remove_thread = if let Some(entries) = map.get_mut(&self.thread_id) {
            entries.retain(|(message_id, _)| message_id != &self.message_id);
            entries.is_empty()
        } else {
            false
        };
        if remove_thread {
            map.remove(&self.thread_id);
        }
    }
}

pub(crate) fn register_active_assistant_tracker(
    thread_id: &str,
    tracker: Arc<AssistantTextTracker>,
) -> ActiveAssistantTrackerGuard {
    let message_id = tracker.message_id().to_string();
    if let Ok(mut map) = ACTIVE_ASSISTANT_TRACKERS.lock() {
        map.entry(thread_id.to_string())
            .or_default()
            .push((message_id.clone(), tracker));
    }
    ActiveAssistantTrackerGuard {
        thread_id: thread_id.to_string(),
        message_id,
    }
}

/// Apply a native steer request's assistantDeliveryMode to the live turn:
/// switching to streaming flushes held buffered text as streaming deltas.
pub(crate) fn apply_assistant_delivery_mode_for_steer(
    conn: &Connection,
    thread_id: &str,
    mode: &str,
) -> Result<(), WsErr> {
    let trackers: Vec<Arc<AssistantTextTracker>> = ACTIVE_ASSISTANT_TRACKERS
        .lock()
        .ok()
        .and_then(|map| {
            map.get(thread_id)
                .map(|entries| entries.iter().map(|(_, t)| t.clone()).collect())
        })
        .unwrap_or_default();
    let attachments_dir = crate::provider_attachments::attachments_dir();
    let buffered = mode == "buffered";
    for tracker in trackers {
        // A steer inserts a user row within the same assistant turn.
        tracker.flush_as_row_boundary_with_conn(conn);
        tracker.switch_delivery_mode_with_conn(conn, &attachments_dir, buffered)?;
    }
    Ok(())
}

const ACP_REASONING_LATE_CHAR_CAP: usize = 24_000;

struct AcpReasoningState {
    buf: String,
    segment: usize,
    open: bool,
    late_buf: String,
    terminal_status: String,
}

/// Live and late reasoning segments for one ACP turn. Terminal reasoning rows
/// are settled at the turn boundary; late thought text is held for the next
/// lifecycle boundary or process exit instead of reopening a settled row.
pub(crate) struct AcpReasoningTracker {
    thread_id: String,
    turn_id: String,
    state: Mutex<AcpReasoningState>,
}

impl AcpReasoningTracker {
    pub(crate) fn new(thread_id: &str, turn_id: &str) -> Self {
        Self {
            thread_id: thread_id.to_string(),
            turn_id: turn_id.to_string(),
            state: Mutex::new(AcpReasoningState {
                buf: String::new(),
                segment: 0,
                open: false,
                late_buf: String::new(),
                terminal_status: "completed".to_string(),
            }),
        }
    }

    fn push_chunk(&self, conn: &Connection, text: &str) -> Result<bool, WsErr> {
        let mut state = self.state.lock().map_err(|_| err("reasoning lock"))?;
        if !state.open {
            state.segment += 1;
            state.buf.clear();
            state.open = true;
        }
        state.buf.push_str(text);
        if state.buf.trim().is_empty() {
            return Ok(false);
        }
        let item_id = format!("acp-reasoning-{}", state.segment);
        let buf = state.buf.clone();
        upsert_reasoning_activity(
            conn,
            &self.thread_id,
            &self.turn_id,
            &item_id,
            &buf,
            "inProgress",
        )
    }

    fn close_segment(&self, conn: &Connection, status: &str) -> Result<bool, WsErr> {
        let mut state = self.state.lock().map_err(|_| err("reasoning lock"))?;
        state.terminal_status = if status == "failed" {
            "failed".to_string()
        } else {
            "completed".to_string()
        };
        if !state.open || state.buf.trim().is_empty() {
            state.open = false;
            state.buf.clear();
            return Ok(false);
        }
        let item_id = format!("acp-reasoning-{}", state.segment);
        let buf = std::mem::take(&mut state.buf);
        state.open = false;
        let wrote = upsert_reasoning_activity(
            conn,
            &self.thread_id,
            &self.turn_id,
            &item_id,
            &buf,
            status,
        )?;
        Ok(wrote)
    }

    fn push_late_chunk(&self, text: &str) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let used = state.late_buf.chars().count();
        let remaining = ACP_REASONING_LATE_CHAR_CAP.saturating_sub(used);
        if remaining == 0 {
            return;
        }
        state.late_buf.extend(text.chars().take(remaining));
    }

    fn settle_late(&self, conn: &Connection) -> Result<bool, WsErr> {
        let mut state = self.state.lock().map_err(|_| err("reasoning lock"))?;
        let late = std::mem::take(&mut state.late_buf);
        let Some(detail) = readable_reasoning_detail(&late) else {
            return Ok(false);
        };
        state.segment += 1;
        let item_id = format!("acp-reasoning-{}", state.segment);
        let status = state.terminal_status.clone();
        upsert_reasoning_activity(
            conn,
            &self.thread_id,
            &self.turn_id,
            &item_id,
            &detail,
            &status,
        )
    }
}

struct LateAcpAssistant {
    session_id: String,
    provider: String,
    lifecycle_generation: Option<String>,
    tracker: Arc<AssistantTextTracker>,
    reasoning: Option<Arc<AcpReasoningTracker>>,
}

/// Finalized ACP turns whose late `session/update` notifications still belong
/// to the settled turn. Late buffered text is held here until the next turn
/// lifecycle boundary, exit, or drop settles it.
static LATE_ACP_ASSISTANTS: LazyLock<Mutex<HashMap<String, LateAcpAssistant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn register_late_acp_assistant(
    thread_id: &str,
    session_id: &str,
    provider: &str,
    lifecycle_generation: Option<&str>,
    tracker: Arc<AssistantTextTracker>,
    reasoning: Option<Arc<AcpReasoningTracker>>,
) {
    if let Ok(mut map) = LATE_ACP_ASSISTANTS.lock() {
        map.insert(
            thread_id.to_string(),
            LateAcpAssistant {
                session_id: session_id.to_string(),
                provider: provider.to_string(),
                lifecycle_generation: lifecycle_generation.map(str::to_string),
                tracker,
                reasoning,
            },
        );
    }
}

fn clear_late_acp_assistants_for_thread(thread_id: &str) {
    if let Ok(mut map) = LATE_ACP_ASSISTANTS.lock() {
        map.remove(thread_id);
    }
}

pub(crate) fn settle_late_acp_assistants_for_thread(
    conn: &Connection,
    thread_id: &str,
    attachments_dir: &std::path::Path,
) -> Result<bool, WsErr> {
    let entry = LATE_ACP_ASSISTANTS.lock().ok().and_then(|map| {
        map.get(thread_id)
            .map(|entry| (entry.tracker.clone(), entry.reasoning.clone()))
    });
    let Some((tracker, reasoning)) = entry else {
        return Ok(false);
    };
    let settled_assistant = tracker.finish_with_conn(conn, attachments_dir)?;
    let settled_reasoning = match reasoning {
        Some(reasoning) => reasoning.settle_late(conn)?,
        None => false,
    };
    Ok(settled_assistant || settled_reasoning)
}

fn apply_late_acp_update(
    conn: &Connection,
    thread_id: &str,
    tracker: &AssistantTextTracker,
    provider: &str,
    session_id: &str,
    lifecycle_generation: Option<&str>,
    reasoning: Option<&AcpReasoningTracker>,
    update: &Value,
    runtime_sequence: i64,
) -> bool {
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    match kind {
        "tool_call" | "tool_call_update" => {
            tracker.flush_as_row_boundary_with_conn(conn);
            let _ = runtime_sequence;
            true
        }
        "agent_message_chunk" => {
            let Some(text) = update.pointer("/content/text").and_then(Value::as_str) else {
                return false;
            };
            tracker.push_chunk(text, &iso_now_ms(), runtime_sequence);
            tracker.flush_pending_with_conn(conn);
            true
        }
        "agent_thought_chunk" => {
            let Some(text) = update.pointer("/content/text").and_then(Value::as_str) else {
                return false;
            };
            let Some(reasoning) = reasoning else {
                return false;
            };
            reasoning.push_late_chunk(text);
            true
        }
        "usage_update" => apply_acp_usage_update(
            conn,
            thread_id,
            tracker.turn_id(),
            provider,
            session_id,
            lifecycle_generation,
            update,
            None,
            false,
        )
        .unwrap_or(false),
        _ => false,
    }
}

fn route_late_acp_notification(v: &Value) -> bool {
    if v.get("method").and_then(Value::as_str) != Some("session/update") {
        return false;
    }
    let Some(params) = v.get("params") else {
        return false;
    };
    let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
        return false;
    };
    let Some(update) = params.get("update") else {
        return false;
    };
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !matches!(
        kind,
        "agent_message_chunk"
            | "agent_thought_chunk"
            | "tool_call"
            | "tool_call_update"
            | "usage_update"
    ) {
        return false;
    }
    let entry = LATE_ACP_ASSISTANTS.lock().ok().and_then(|map| {
        map.iter()
            .find(|(_, entry)| entry.session_id == session_id)
            .map(|(thread_id, entry)| {
                (
                    thread_id.clone(),
                    entry.provider.clone(),
                    entry.lifecycle_generation.clone(),
                    entry.tracker.clone(),
                    entry.reasoning.clone(),
                )
            })
    });
    let Some((thread_id, provider, lifecycle_generation, tracker, reasoning)) = entry else {
        return false;
    };
    let Ok(conn) = open_state_rw() else {
        return true;
    };
    let sequence = next_provider_runtime_sequence();
    apply_late_acp_update(
        &conn,
        &thread_id,
        &tracker,
        &provider,
        session_id,
        lifecycle_generation.as_deref(),
        reasoning.as_deref(),
        update,
        sequence,
    );
    true
}

fn settle_all_late_acp_assistants_for_exit() {
    let thread_ids: Vec<String> = LATE_ACP_ASSISTANTS
        .lock()
        .ok()
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default();
    if let Ok(conn) = open_state_rw() {
        let attachments_dir = crate::provider_attachments::attachments_dir();
        for thread_id in &thread_ids {
            if let Err(e) =
                settle_late_acp_assistants_for_thread(&conn, thread_id, &attachments_dir)
            {
                eprintln!(
                    "acp_runner: late assistant settle failed for {thread_id}: {}",
                    e.0
                );
            }
        }
    }
    clear_late_acp_assistants_for_thread_if_any();
}

fn clear_late_acp_assistants_for_thread_if_any() {
    if let Ok(mut map) = LATE_ACP_ASSISTANTS.lock() {
        map.clear();
    }
}

pub(crate) fn turn_start_delivery_mode(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
) -> String {
    conn.query_row(
        "SELECT payload_json FROM orchestration_events \
         WHERE stream_id = ?1 AND event_type = 'thread.turn-start-requested' \
           AND json_extract(payload_json, '$.messageId') = ?2 \
         ORDER BY rowid DESC LIMIT 1",
        params![thread_id, message_id],
        |row| row.get::<_, String>(0),
    )
    .ok()
    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
    .and_then(|payload| {
        payload
            .get("assistantDeliveryMode")
            .and_then(Value::as_str)
            .map(str::to_string)
    })
    .unwrap_or_else(|| "streaming".to_string())
}

/// Append one assistant delta (or finalize the assistant message when
/// `streaming` is false). The non-streaming path mirrors upstream
/// `finalizeAssistantMessage` so empty messages are skipped and buffered text
/// is dispatched as final segment deltas before completion.
pub(crate) fn append_assistant_text(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
    turn_id: &str,
    delta: &str,
    streaming: bool,
) -> Result<(), WsErr> {
    let attachments_dir = crate::provider_attachments::attachments_dir();
    if !streaming {
        finalize_assistant_message(
            conn,
            &FinalizeAssistantMessageInput {
                thread_id,
                message_id,
                turn_id,
                buffered_text: delta,
                fallback_text: None,
                async_questions: None,
                segments: &[],
                segments_spilled: false,
                attachments_dir: &attachments_dir,
            },
        )?;
        return Ok(());
    }
    let now = iso_now_ms();
    let segment_metadata = if delta.is_empty()
        || assistant_message_exists(conn, thread_id, message_id)?
    {
        None
    } else {
        Some((now.clone(), next_provider_runtime_sequence()))
    };
    append_assistant_streaming_delta(
        conn,
        thread_id,
        message_id,
        turn_id,
        delta,
        segment_metadata.as_ref().map(|(started_at, _)| started_at.as_str()),
        segment_metadata.as_ref().map(|(_, sequence)| *sequence),
        &now,
    )
}

const MAX_ACTIVITY_DATA_JSON_CHARS: usize = 16_000;
const MAX_ACTIVITY_DATA_STRING_CHARS: usize = 2_000;
const MAX_ACTIVITY_DATA_ARRAY_ITEMS: usize = 24;
const MAX_ACTIVITY_DATA_OBJECT_KEYS: usize = 64;
const ACTIVITY_DATA_TRUNCATION_MARKER: &str = "__synaraTruncated";

fn js_string_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn truncate_json_string(value: &str, limit: usize) -> String {
    if js_string_len(value) <= limit {
        return value.to_string();
    }
    let keep = limit.saturating_sub("... [truncated]".len());
    let mut out = String::new();
    let mut used = 0usize;
    for ch in value.chars() {
        let width = ch.len_utf16();
        if used + width > keep {
            break;
        }
        out.push(ch);
        used += width;
    }
    out.push_str("... [truncated]");
    out
}

fn activity_payload_key_rank(key: &str) -> u32 {
    match key {
        "itemType" => 0,
        "status" => 1,
        "title" => 2,
        "detail" => 3,
        "toolName" => 4,
        "tool" => 5,
        "toolCallId" => 6,
        "callID" => 7,
        "callId" => 8,
        "command" => 9,
        "cmd" => 10,
        "input" => 11,
        "rawInput" => 12,
        "arguments" => 13,
        "args" => 14,
        "params" => 15,
        "item" => 16,
        "result" => 17,
        "rawOutput" => 18,
        "output" => 19,
        "data" => 20,
        "commandActions" => 21,
        "files" => 22,
        "changes" => 23,
        "path" => 24,
        "file" => 25,
        "filePath" => 26,
        "stdout" => 27,
        "stderr" => 28,
        "content" => 29,
        "totalFiles" => 30,
        "truncated" => 31,
        _ => 100,
    }
}

fn compare_activity_payload_entries(
    left: &(&String, &Value),
    right: &(&String, &Value),
) -> std::cmp::Ordering {
    activity_payload_key_rank(left.0)
        .cmp(&activity_payload_key_rank(right.0))
        .then_with(|| left.0.cmp(right.0))
}

fn activity_marker_object(extra: Option<(&str, Value)>) -> Value {
    let mut object = serde_json::Map::new();
    object.insert(
        ACTIVITY_DATA_TRUNCATION_MARKER.to_string(),
        Value::Bool(true),
    );
    if let Some((key, value)) = extra {
        object.insert(key.to_string(), value);
    }
    Value::Object(object)
}

fn truncate_json_value(
    value: &Value,
    string_limit: usize,
    array_items: usize,
    object_keys: usize,
    depth: usize,
) -> Value {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
        Value::String(text) => Value::String(truncate_json_string(text, string_limit)),
        Value::Array(items) => {
            if depth == 0 {
                return activity_marker_object(None);
            }
            let retained_len = items.len().min(array_items);
            let mut retained: Vec<Value> = items[..retained_len]
                .iter()
                .map(|entry| {
                    truncate_json_value(
                        entry,
                        string_limit,
                        array_items,
                        object_keys,
                        depth - 1,
                    )
                })
                .collect();
            if items.len() > array_items {
                retained.push(activity_marker_object(Some((
                    "omittedItems",
                    json!(items.len() - array_items),
                ))));
            }
            Value::Array(retained)
        }
        Value::Object(object) => {
            if depth == 0 {
                return activity_marker_object(None);
            }
            let mut entries: Vec<(&String, &Value)> = object.iter().collect();
            entries.sort_by(compare_activity_payload_entries);
            let retained_len = entries.len().min(object_keys);
            let mut retained = serde_json::Map::new();
            for (key, entry) in &entries[..retained_len] {
                retained.insert(
                    (*key).clone(),
                    truncate_json_value(
                        entry,
                        string_limit,
                        array_items,
                        object_keys,
                        depth - 1,
                    ),
                );
            }
            if entries.len() > object_keys {
                retained.insert(
                    ACTIVITY_DATA_TRUNCATION_MARKER.to_string(),
                    Value::Bool(true),
                );
                retained.insert(
                    "omittedKeys".to_string(),
                    json!(entries.len() - object_keys),
                );
            }
            Value::Object(retained)
        }
    }
}

fn with_activity_truncation_metadata(bounded: Value, original_json_chars: usize) -> Value {
    match bounded {
        Value::Object(mut object) => {
            object.insert(
                ACTIVITY_DATA_TRUNCATION_MARKER.to_string(),
                Value::Bool(true),
            );
            object.insert(
                "originalJsonChars".to_string(),
                json!(original_json_chars),
            );
            Value::Object(object)
        }
        other => {
            let mut object = serde_json::Map::new();
            object.insert(
                ACTIVITY_DATA_TRUNCATION_MARKER.to_string(),
                Value::Bool(true),
            );
            object.insert(
                "originalJsonChars".to_string(),
                json!(original_json_chars),
            );
            object.insert("value".to_string(), other);
            Value::Object(object)
        }
    }
}

fn serialized_json_chars(value: &Value) -> usize {
    js_string_len(&serde_json::to_string(value).unwrap_or_else(|_| "null".to_string()))
}

/// Bound a provider payload's `data` the way upstream `boundActivityData`
/// does: leave anything under the JSON cap untouched, otherwise compact with
/// truncation metadata and fall back to a short preview for pathological
/// nesting.
pub(crate) fn bound_activity_data(value: &Value) -> Value {
    let serialized = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
    let original_json_chars = js_string_len(&serialized);
    if original_json_chars <= MAX_ACTIVITY_DATA_JSON_CHARS {
        return value.clone();
    }

    let compact = with_activity_truncation_metadata(
        truncate_json_value(
            value,
            MAX_ACTIVITY_DATA_STRING_CHARS,
            MAX_ACTIVITY_DATA_ARRAY_ITEMS,
            MAX_ACTIVITY_DATA_OBJECT_KEYS,
            6,
        ),
        original_json_chars,
    );
    if serialized_json_chars(&compact) <= MAX_ACTIVITY_DATA_JSON_CHARS {
        return compact;
    }

    let bounded = with_activity_truncation_metadata(
        truncate_json_value(value, 800, 12, 32, 4),
        original_json_chars,
    );
    if serialized_json_chars(&bounded) <= MAX_ACTIVITY_DATA_JSON_CHARS {
        return bounded;
    }

    let mut fallback = serde_json::Map::new();
    fallback.insert(
        ACTIVITY_DATA_TRUNCATION_MARKER.to_string(),
        Value::Bool(true),
    );
    fallback.insert(
        "originalJsonChars".to_string(),
        json!(original_json_chars),
    );
    fallback.insert(
        "preview".to_string(),
        Value::String(truncate_json_string(
            &serialized,
            MAX_ACTIVITY_DATA_STRING_CHARS,
        )),
    );
    Value::Object(fallback)
}

const EXACT_SENSITIVE_KEYS: &[&str] = &[
    "accesskey",
    "accesskeyid",
    "apikey",
    "authtoken",
    "authorization",
    "clientsecret",
    "cookie",
    "cookies",
    "credential",
    "credentials",
    "idtoken",
    "passphrase",
    "passwd",
    "password",
    "privatekey",
    "proxyauthorization",
    "pwd",
    "refreshtoken",
    "secret",
    "secretkey",
    "sessiontoken",
    "setcookie",
    "token",
];
const SECRET_TERMINAL_WORDS: &[&str] = &[
    "authorization",
    "cookie",
    "cookies",
    "credential",
    "credentials",
    "passphrase",
    "passwd",
    "password",
    "pwd",
    "secret",
    "secrets",
];
const TOKEN_TERMINAL_WORDS: &[&str] = &["token", "tokens"];
const SECRET_TOKEN_QUALIFIERS: &[&str] = &[
    "access", "api", "auth", "bearer", "bot", "client", "gateway", "id", "jwt", "machine",
    "oauth", "personal", "refresh", "secret", "service", "session", "sso", "user", "webhook",
];
pub(crate) const REDACTED_SENSITIVE_VALUE: &str = "[redacted]";

fn sensitive_key_tokens(key: &str) -> Vec<String> {
    let chars: Vec<char> = key.chars().collect();
    let mut spaced = String::with_capacity(key.len() * 2);
    for (index, &ch) in chars.iter().enumerate() {
        let previous = index.checked_sub(1).and_then(|i| chars.get(i));
        let next = chars.get(index + 1);
        let boundary = match previous {
            Some(&prev)
                if (prev.is_ascii_lowercase() || prev.is_ascii_digit())
                    && ch.is_ascii_uppercase() =>
            {
                true
            }
            Some(&prev)
                if prev.is_ascii_uppercase()
                    && ch.is_ascii_uppercase()
                    && next.is_some_and(|c| c.is_ascii_lowercase()) =>
            {
                true
            }
            _ => false,
        };
        if boundary {
            spaced.push(' ');
        }
        spaced.push(ch);
    }
    spaced
        .to_ascii_lowercase()
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .collect()
}

/// Upstream `isSensitiveKey`: a JSON key names a credential when it is a
/// provider credential environment name or follows the normalized key/token
/// word tables.
pub(crate) fn is_sensitive_key(key: &str) -> bool {
    let provider_key = key.trim().to_ascii_uppercase();
    if crate::provider_env::PROVIDER_CREDENTIAL_KEYS
        .iter()
        .any(|candidate| *candidate == provider_key)
    {
        return true;
    }
    let normalized: String = key
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    if EXACT_SENSITIVE_KEYS.contains(&normalized.as_str()) {
        return true;
    }
    let tokens = sensitive_key_tokens(key);
    let Some(terminal) = tokens.last().map(String::as_str) else {
        return false;
    };
    if SECRET_TERMINAL_WORDS.contains(&terminal) {
        return true;
    }
    if TOKEN_TERMINAL_WORDS.contains(&terminal) {
        let qualifier = tokens.len().checked_sub(2).map(|index| tokens[index].as_str());
        return match qualifier {
            None => true,
            Some(qualifier) => SECRET_TOKEN_QUALIFIERS.contains(&qualifier),
        };
    }
    terminal == "key"
        && tokens[..tokens.len() - 1]
            .iter()
            .any(|token| matches!(token.as_str(), "api" | "private" | "proxy" | "secret"))
}

/// Upstream `redactSensitiveJsonFields`: replace every credential-named field
/// with the redaction marker before an approval payload is persisted.
pub(crate) fn redact_sensitive_json_fields(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut redacted = serde_json::Map::with_capacity(object.len());
            for (key, entry) in object {
                if is_sensitive_key(key) {
                    redacted.insert(
                        key.clone(),
                        Value::String(REDACTED_SENSITIVE_VALUE.to_string()),
                    );
                } else {
                    redacted.insert(key.clone(), redact_sensitive_json_fields(entry));
                }
            }
            Value::Object(redacted)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(redact_sensitive_json_fields)
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Upstream `requestedPermissionProfile`: only a `permissions_approval` request
/// carries a permission profile, derived from `args.permissions` when it is a
/// non-empty object and bounded the same way activity data is.
pub(crate) fn requested_permission_profile(request_type: &str, args: &Value) -> Option<Value> {
    if request_type != "permissions_approval" {
        return None;
    }
    let permissions = args.get("permissions")?.as_object()?;
    if permissions.is_empty() {
        return None;
    }
    let redacted = redact_sensitive_json_fields(&Value::Object(permissions.clone()));
    Some(bound_activity_data(&redacted))
}

/// Upstream `requestKindFromCanonicalRequestType`: canonical approval request
/// types map onto the renderable request kinds, including legacy Claude
/// `dynamic_tool_call` rows.
pub(crate) fn approval_request_kind_from_type(request_type: &str) -> Option<&'static str> {
    match request_type {
        "command_execution_approval" | "exec_command_approval" => Some("command"),
        "file_read_approval" => Some("file-read"),
        "permissions_approval" => Some("permissions"),
        "tool_approval" | "dynamic_tool_call" => Some("tool"),
        "file_change_approval" | "apply_patch_approval" => Some("file-change"),
        _ => None,
    }
}

/// Upstream summary selection for `approval.requested` activities.
pub(crate) fn approval_requested_summary(request_kind: Option<&str>) -> &'static str {
    match request_kind {
        Some("command") => "Command approval requested",
        Some("file-read") => "File-read approval requested",
        Some("file-change") => "File-change approval requested",
        Some("permissions") => "Permission approval requested",
        Some("tool") => "Tool approval requested",
        _ => "Approval requested",
    }
}

/// Upstream `truncateDetail(value, MAX_ACTIVITY_DATA_STRING_CHARS)`.
pub(crate) fn truncate_activity_detail(value: &str) -> String {
    truncate_activity_detail_to(value, MAX_ACTIVITY_DATA_STRING_CHARS)
}

fn truncate_activity_detail_to(value: &str, limit: usize) -> String {
    if js_string_len(value) <= limit {
        return value.to_string();
    }
    let keep = limit.saturating_sub(3);
    let mut out = String::new();
    let mut used = 0usize;
    for ch in value.chars() {
        let width = ch.len_utf16();
        if used + width > keep {
            break;
        }
        out.push(ch);
        used += width;
    }
    out.push_str("...");
    out
}

const MAX_TOOL_PRESENTATION_ROWS: usize = 12;
const MAX_TOOL_PRESENTATION_NAME_CHARS: usize = 128;
const MAX_TOOL_PRESENTATION_VALUE_CHARS: usize = 900;

fn redact_sensitive_json_fields_tracked(value: &Value) -> (Value, bool) {
    match value {
        Value::Object(object) => {
            let mut redacted = serde_json::Map::new();
            let mut changed = false;
            for (key, entry) in object {
                if is_sensitive_key(key) {
                    changed = true;
                    redacted.insert(
                        key.clone(),
                        Value::String(REDACTED_SENSITIVE_VALUE.to_string()),
                    );
                } else {
                    let (entry, entry_changed) = redact_sensitive_json_fields_tracked(entry);
                    changed = changed || entry_changed;
                    redacted.insert(key.clone(), entry);
                }
            }
            (Value::Object(redacted), changed)
        }
        Value::Array(items) => {
            let mut changed = false;
            let redacted = items
                .iter()
                .map(|entry| {
                    let (entry, entry_changed) = redact_sensitive_json_fields_tracked(entry);
                    changed = changed || entry_changed;
                    entry
                })
                .collect();
            (Value::Array(redacted), changed)
        }
        other => (other.clone(), false),
    }
}

fn redact_structured_tool_param_string(value: &str) -> String {
    let trimmed = value.trim();
    if !trimmed.starts_with('{') && !trimmed.starts_with('[') {
        return value.to_string();
    }
    let Ok(parsed) = serde_json::from_str::<Value>(value) else {
        return value.to_string();
    };
    if !parsed.is_object() && !parsed.is_array() {
        return value.to_string();
    }
    let (redacted, changed) = redact_sensitive_json_fields_tracked(&parsed);
    if changed {
        serde_json::to_string(&redacted).unwrap_or_else(|_| value.to_string())
    } else {
        value.to_string()
    }
}

fn tool_param_display_value(
    name: Option<&str>,
    display_name: Option<&str>,
    value: Option<&Value>,
) -> String {
    if name.is_some_and(is_sensitive_key) || display_name.is_some_and(is_sensitive_key) {
        return REDACTED_SENSITIVE_VALUE.to_string();
    }
    match value {
        Some(Value::String(text)) => redact_structured_tool_param_string(text),
        Some(other) => serde_json::to_string(&redact_sensitive_json_fields(other))
            .unwrap_or_else(|_| other.to_string()),
        None => "undefined".to_string(),
    }
}

/// Upstream `requestedMcpToolCallPresentation`: approval cards render
/// `toolParamsDisplay` rows for tool approvals, flattening raw tool input and
/// redacting/bounding every displayed name and value before persistence.
pub(crate) fn requested_mcp_tool_call_presentation(
    request_type: &str,
    args: &Value,
) -> serde_json::Map<String, Value> {
    let mut presentation = serde_json::Map::new();
    if request_type != "tool_approval" && request_type != "dynamic_tool_call" {
        return presentation;
    }
    let Some(args_obj) = args.as_object() else {
        return presentation;
    };
    let metadata = args_obj
        .get("_meta")
        .and_then(Value::as_object);
    let title = metadata
        .and_then(|metadata| metadata.get("tool_title"))
        .and_then(Value::as_str)
        .filter(|title| !title.is_empty());
    let tool_name = metadata
        .and_then(|metadata| metadata.get("tool_name"))
        .and_then(Value::as_str)
        .or_else(|| args_obj.get("toolName").and_then(Value::as_str))
        .filter(|name| !name.is_empty());
    let raw_params: Option<Vec<Value>> =
        if let Some(Value::Array(items)) = metadata.and_then(|metadata| metadata.get("tool_params_display"))
        {
            Some(items.clone())
        } else {
            match args_obj.get("input").and_then(Value::as_object) {
                Some(input) if !input.is_empty() => Some(
                    input
                        .iter()
                        .map(|(name, value)| json!({"name": name, "value": value}))
                        .collect(),
                ),
                _ => None,
            }
        };

    if let Some(title) = title {
        presentation.insert(
            "title".to_string(),
            Value::String(truncate_json_string(
                title,
                MAX_TOOL_PRESENTATION_NAME_CHARS,
            )),
        );
    }
    if let Some(tool_name) = tool_name {
        presentation.insert("toolName".to_string(), Value::String(tool_name.to_string()));
    }
    if let Some(raw_params) = raw_params {
        let rows = raw_params
            .iter()
            .take(MAX_TOOL_PRESENTATION_ROWS)
            .map(|entry| {
                let row = entry.as_object();
                let name = row
                    .and_then(|row| row.get("name"))
                    .and_then(Value::as_str);
                let display_name = row
                    .and_then(|row| row.get("display_name"))
                    .and_then(Value::as_str);
                let value = row.and_then(|row| row.get("value"));
                let mut retained = serde_json::Map::new();
                if let Some(display_name) = display_name.filter(|name| !name.is_empty()) {
                    retained.insert(
                        "display_name".to_string(),
                        Value::String(truncate_json_string(
                            display_name,
                            MAX_TOOL_PRESENTATION_NAME_CHARS,
                        )),
                    );
                }
                retained.insert(
                    "name".to_string(),
                    Value::String(truncate_json_string(
                        name.unwrap_or("argument"),
                        MAX_TOOL_PRESENTATION_NAME_CHARS,
                    )),
                );
                let display_value = tool_param_display_value(name, display_name, value);
                retained.insert(
                    "value".to_string(),
                    Value::String(truncate_json_string(
                        &display_value,
                        MAX_TOOL_PRESENTATION_VALUE_CHARS,
                    )),
                );
                Value::Object(retained)
            })
            .collect();
        presentation.insert(
            "toolParamsDisplay".to_string(),
            Value::Array(rows),
        );
    }
    presentation
}

fn bound_activity_payload(payload: &Value) -> Value {
    let Some(object) = payload.as_object() else {
        return payload.clone();
    };
    let Some(data) = object.get("data") else {
        return payload.clone();
    };
    let mut bounded = object.clone();
    bounded.insert("data".to_string(), bound_activity_data(data));
    Value::Object(bounded)
}

pub(crate) fn upsert_activity(
    conn: &Connection,
    activity_id: &str,
    thread_id: &str,
    turn_id: &str,
    tone: &str,
    kind: &str,
    summary: &str,
    payload: &Value,
) -> Result<(), WsErr> {
    let now = iso_now_ms();
    let stored_payload = bound_activity_payload(payload);
    let existing: Option<(i64, String)> = conn
        .query_row(
            "SELECT sequence, created_at FROM projection_thread_activities WHERE activity_id = ?1",
            params![activity_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    let next_seq = existing
        .as_ref()
        .map(|(sequence, _)| *sequence)
        .unwrap_or_else(|| {
            conn.query_row(
                "SELECT COALESCE(MAX(sequence), 0) + 1 FROM projection_thread_activities \
             WHERE thread_id = ?1",
                params![thread_id],
                |r| r.get(0),
            )
            .unwrap_or(1)
        });
    let created_at = existing
        .map(|(_, created)| created)
        .unwrap_or_else(|| now.clone());
    let activity = json!({
        "id": activity_id,
        "tone": tone,
        "kind": kind,
        "summary": summary,
        "payload": &stored_payload,
        "turnId": turn_id,
        "sequence": next_seq,
        "createdAt": created_at,
    });
    conn.execute(
        "INSERT OR REPLACE INTO projection_thread_activities \
         (activity_id, thread_id, turn_id, tone, kind, summary, payload_json, created_at, sequence) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            activity_id,
            thread_id,
            turn_id,
            tone,
            kind,
            summary,
            stored_payload.to_string(),
            created_at,
            next_seq
        ],
    )
    .map_err(|e| err(format!("activity projection: {e}")))?;
    append_event(
        conn,
        thread_id,
        "thread.activity-appended",
        &now,
        json!({
            "threadId": thread_id,
            "activity": activity,
        }),
    )?;
    crate::orchestration_engine::project_pending_interaction_activity(conn, thread_id, &activity)?;
    Ok(())
}

pub(crate) fn append_activity(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
    tone: &str,
    kind: &str,
    summary: &str,
    payload: &Value,
) -> Result<(), WsErr> {
    upsert_activity(
        conn,
        &uuid_v4(),
        thread_id,
        turn_id,
        tone,
        kind,
        summary,
        payload,
    )
}

/// Upstream `buildContextWindowActivityPayload` usage-session identity:
/// Cursor and Codex use the native provider thread id verbatim; every other
/// provider scopes it by the session's lifecycle generation when one exists.
/// The caller supplies `provider_thread_id` only when the runtime event
/// carries `providerRefs.providerThreadId`.
pub(crate) fn usage_session_id(
    provider: &str,
    provider_thread_id: Option<&str>,
    lifecycle_generation: Option<&str>,
) -> Option<String> {
    let provider_thread_id = provider_thread_id?;
    if provider == "cursor" || provider == "codex" {
        return Some(provider_thread_id.to_string());
    }
    match lifecycle_generation.filter(|generation| !generation.is_empty()) {
        Some(generation) => Some(format!("{provider_thread_id}:{generation}")),
        None => Some(provider_thread_id.to_string()),
    }
}

/// Upstream `buildContextWindowActivityPayload`: flatten a normalized usage
/// snapshot into the context-window activity payload, stamping the emitting
/// provider and optional usage session. Snapshots without any token signal are
/// not projected.
pub(crate) fn context_window_activity_payload(
    provider: &str,
    usage: &Value,
    usage_session_id: Option<&str>,
) -> Option<Value> {
    let object = usage.as_object()?;
    let number = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
    };
    let has_token_usage = number("usedTokens").is_some_and(|value| value > 0.0);
    let has_percent_usage = number("usedPercent").is_some();
    let has_known_window = number("maxTokens").is_some();
    let has_processed_tokens = number("totalProcessedTokens").is_some_and(|value| value > 0.0);
    if !has_token_usage && !has_percent_usage && !has_known_window && !has_processed_tokens {
        return None;
    }
    let mut payload = object.clone();
    payload.insert("provider".to_string(), json!(provider));
    if let Some(session_id) = usage_session_id {
        payload.insert("usageSessionId".to_string(), json!(session_id));
    }
    Some(Value::Object(payload))
}

/// Upstream `dispatchActivityUpdate` dedupe for `context-window.updated`: the
/// identity is per thread/provider and a consecutive identical snapshot
/// (including its turn) is suppressed instead of appending another event.
/// Late updates stay accepted; they never reopen messages or turn rows.
pub(crate) fn append_context_window_updated(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
    provider: &str,
    usage: &Value,
    usage_session_id: Option<&str>,
) -> Result<bool, WsErr> {
    let Some(payload) = context_window_activity_payload(provider, usage, usage_session_id) else {
        return Ok(false);
    };
    let previous: Option<(String, String)> = conn
        .query_row(
            "SELECT COALESCE(turn_id, ''), payload_json FROM projection_thread_activities \
             WHERE thread_id = ?1 AND kind = 'context-window.updated' \
               AND json_extract(payload_json, '$.provider') = ?2 \
             ORDER BY (CASE WHEN sequence IS NULL THEN 0 ELSE 1 END) DESC, sequence DESC, \
                      created_at DESC, activity_id DESC LIMIT 1",
            params![thread_id, provider],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| err(format!("context window lookup: {e}")))?;
    if let Some((previous_turn, raw_payload)) = previous {
        let same_payload = serde_json::from_str::<Value>(&raw_payload)
            .ok()
            .is_some_and(|previous_payload| previous_payload == payload);
        if same_payload && previous_turn == turn_id {
            return Ok(false);
        }
    }
    append_activity(
        conn,
        thread_id,
        turn_id,
        "info",
        "context-window.updated",
        "Context window updated",
        &payload,
    )?;
    Ok(true)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// Readable reasoning excludes HTML comment-only scaffolding. Empty and
/// comment-only boundaries stay hidden like upstream's reasoning projection.
pub(crate) fn readable_reasoning_detail(value: &str) -> Option<String> {
    let mut stripped = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("<!--") {
        if let Some(end) = rest[start + 4..].find("-->") {
            stripped.push_str(&rest[..start]);
            rest = &rest[start + 4 + end + 3..];
        } else {
            stripped.push_str(rest);
            rest = "";
            break;
        }
    }
    stripped.push_str(rest);
    if stripped.trim().is_empty() {
        None
    } else {
        Some(value.trim().to_string())
    }
}

/// Stable reasoning row shared by providers that stream thought deltas. The
/// activity id is deterministic for one provider reasoning item, so updates
/// rewrite one row instead of appending hundreds of fragments. Interruption or
/// failure is final, a delayed delta must not reopen a completed row, and a
/// repeat of the stored payload emits no duplicate activity event.
pub(crate) fn upsert_reasoning_activity(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
    item_id: &str,
    detail: &str,
    status: &str,
) -> Result<bool, WsErr> {
    let cap = if status == "inProgress" {
        4_000
    } else {
        24_000
    };
    let activity_id = format!("reasoning-{thread_id}-{turn_id}-{item_id}");
    let payload = json!({
        "itemType": "reasoning",
        "status": status,
        "detail": truncate_chars(detail, cap),
        "data": {"toolCallId": item_id},
    });
    let existing_payload: Option<String> = conn
        .query_row(
            "SELECT payload_json FROM projection_thread_activities WHERE activity_id = ?1",
            params![activity_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| err(format!("activity lookup: {e}")))?;
    if let Some(raw) = existing_payload {
        if let Ok(existing) = serde_json::from_str::<Value>(&raw) {
            let existing_status = existing
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("");
            if existing_status == "failed" {
                return Ok(false);
            }
            if existing_status == "completed" && status != "completed" {
                return Ok(false);
            }
            if existing == payload {
                return Ok(false);
            }
        }
    }
    upsert_activity(
        conn,
        &activity_id,
        thread_id,
        turn_id,
        "info",
        "task.progress",
        "Reasoning trace",
        &payload,
    )?;
    Ok(true)
}

/// Stop a running turn for the thread: send `session/cancel`, so the session
/// reports a cancelled prompt instead of being killed mid-write.
pub fn cancel_turn(thread_id: &str) {
    let (stdin, session_id, flag) = match RUNNING.lock() {
        Ok(m) => match m.get(thread_id) {
            Some(rt) => (
                rt.stdin.clone(),
                rt.session_id.clone(),
                rt.cancelled.clone(),
            ),
            None => return,
        },
        Err(_) => return,
    };
    flag.store(true, Ordering::SeqCst);
    let cancel = json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": {"sessionId": session_id},
    });
    if let Ok(mut s) = stdin.lock() {
        let _ = s.write_all(cancel.to_string().as_bytes());
        let _ = s.write_all(b"\n");
        let _ = s.flush();
    }
}

/// A live ACP process parked between turns of the same thread. Upstream's
/// shared runtime keeps one authenticated agent process per session alive;
/// parking the child, its RPC transport and the session id lets the next
/// turn prompt the same session directly instead of respawning the CLI and
/// replaying the transcript through `session/load` every time.
struct ParkedSession {
    child: Child,
    rpc: Rpc,
    session_id: String,
    /// provider|runtimeMode|cwd — spawn-fixed inputs invalidate the parked
    /// process. Devin/generic ACP model and effort stay outside that identity
    /// because session config options can switch them live.
    launch_key: String,
    lifecycle_generation: Option<String>,
    active_model: Option<String>,
    active_effort: Option<String>,
    history: Arc<Mutex<Vec<String>>>,
}

static PARKED: LazyLock<Mutex<HashMap<String, ParkedSession>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn drop_parked(mut parked: ParkedSession) {
    let _ = parked.child.kill();
    let _ = parked.child.wait();
}

/// True when an ACP error means the agent requires authentication before
/// the session can be created.
fn is_auth_required_error(e: &WsErr) -> bool {
    let msg = e.0.to_lowercase();
    msg.contains("auth") || msg.contains("login") || msg.contains("unauthorized")
}

/// Pick an authentication method the agent advertised in `authMethods`.
/// Provider preferences mirror the upstream support modules (non-interactive
/// cached/token methods first); otherwise fall back to the first advertised
/// method, which is what a fresh CLI login would use.
fn select_auth_method(provider: &str, methods: &[Value]) -> Option<String> {
    let preferred: &[&str] = match provider {
        "devin" | "devinCloud" => &["cached_token", "windsurf-api-key"],
        "cursor" => &["cursor_login"],
        "antigravity" => &["gemini-api-key", "oauth-personal"],
        _ => &[],
    };
    let id_of = |m: &Value| m.get("id").and_then(Value::as_str).map(str::to_string);
    for want in preferred {
        if let Some(found) = methods.iter().find_map(|m| {
            let id = id_of(m)?;
            if id == *want { Some(id) } else { None }
        }) {
            return Some(found);
        }
    }
    methods.iter().find_map(id_of)
}


#[derive(Default)]
struct DevinStoredCredentials {
    api_key: Option<String>,
    api_server_url: Option<String>,
}

fn parse_devin_toml_string(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if value.starts_with('"') {
        let end = value.rfind('"')?;
        if end == 0 {
            return None;
        }
        let parsed = value[1..end].trim();
        return (!parsed.is_empty()).then(|| parsed.to_string());
    }
    if value.starts_with('\'') {
        let end = value.rfind('\'')?;
        if end == 0 {
            return None;
        }
        let parsed = value[1..end].trim();
        return (!parsed.is_empty()).then(|| parsed.to_string());
    }
    let parsed = value.split('#').next().unwrap_or("").trim();
    (!parsed.is_empty()).then(|| parsed.to_string())
}

fn parse_devin_credentials_toml(raw: &str) -> DevinStoredCredentials {
    let mut out = DevinStoredCredentials::default();
    for line in raw.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        let Some(parsed) = parse_devin_toml_string(value) else {
            continue;
        };
        match key.trim() {
            "windsurf_api_key" => out.api_key = Some(parsed),
            "api_server_url" => out.api_server_url = Some(parsed),
            _ => {}
        }
    }
    out
}

fn devin_credentials_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(app_data) = std::env::var_os("APPDATA") {
            return Some(PathBuf::from(app_data).join("devin/credentials.toml"));
        }
        return None;
    }
    #[cfg(not(windows))]
    {
        if let Some(data_home) = std::env::var_os("XDG_DATA_HOME") {
            return Some(PathBuf::from(data_home).join("devin/credentials.toml"));
        }
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|home| home.join(".local/share/devin/credentials.toml"))
    }
}

fn read_devin_stored_credentials() -> DevinStoredCredentials {
    let Some(path) = devin_credentials_path() else {
        return DevinStoredCredentials::default();
    };
    std::fs::read_to_string(path)
        .map(|raw| parse_devin_credentials_toml(&raw))
        .unwrap_or_default()
}

fn env_value(keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        std::env::var(key)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })
}

fn loopback_hostname(hostname: &str) -> bool {
    let host = hostname
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host == "::1"
        || host.split('.').count() == 4 && host.starts_with("127.")
}

/// Validate a Devin API endpoint without ever carrying credentials in it.
/// HTTPS is accepted everywhere; HTTP is accepted only for loopback testing.
fn validate_devin_api_server_url(raw: Option<String>) -> Result<Option<String>, &'static str> {
    let Some(candidate) = raw.map(|value| value.trim().to_string()).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let Some((scheme, rest)) = candidate.split_once("://") else {
        return Err("malformed");
    };
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..host_end];
    if authority.contains('@') {
        return Err("credentials_in_url");
    }
    let host = if authority.starts_with('[') {
        authority
            .split_once(']')
            .map(|(host, _)| host.trim_start_matches('['))
            .unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    let secure = scheme.eq_ignore_ascii_case("https");
    let local_http = scheme.eq_ignore_ascii_case("http") && loopback_hostname(host);
    if !secure && !local_http {
        return Err("unsupported_scheme_or_insecure_non_loopback");
    }
    let mut url = candidate.split('#').next().unwrap_or("").to_string();
    if let Some((base, _query)) = url.clone().split_once('?') {
        url = base.to_string();
    }
    while url.ends_with('/') {
        url.pop();
    }
    Ok(Some(url))
}

pub(crate) fn devin_has_headless_credentials() -> bool {
    env_value(&["WINDSURF_API_KEY", "DEVIN_API_KEY", "windsurf_api_key"]).is_some()
        || read_devin_stored_credentials().api_key.is_some()
}

fn devin_auth_payload(methods: &[Value]) -> Option<Value> {
    let ids: Vec<&str> = methods
        .iter()
        .filter_map(|method| method.get("id").and_then(Value::as_str))
        .collect();
    if ids.is_empty() {
        return None;
    }
    let stored = read_devin_stored_credentials();
    let api_key = env_value(&["WINDSURF_API_KEY", "DEVIN_API_KEY", "windsurf_api_key"])
        .or(stored.api_key);
    let api_server = env_value(&["WINDSURF_API_SERVER_URL", "DEVIN_API_SERVER_URL"])
        .or(stored.api_server_url);
    let endpoint = validate_devin_api_server_url(api_server).ok().flatten();
    if let Some(api_key) = api_key {
        let method = ["windsurf-api-key", "windsurf.api_key", "devin.api_key", "api_key"]
            .iter()
            .find(|wanted| ids.contains(*wanted))
            .map(|value| value.to_string())
            .or_else(|| ids.contains(&"devin-browser").then(|| "windsurf-api-key".to_string()));
        if let Some(method_id) = method {
            let mut meta = json!({"headless": true, "api_key": api_key});
            if let Some(endpoint) = endpoint.clone() {
                meta["api_server_url"] = json!(endpoint);
            }
            return Some(json!({"methodId": method_id, "_meta": meta}));
        }
    }
    if ids.contains(&"cached_token") {
        return Some(json!({"methodId": "cached_token", "_meta": {"headless": true}}));
    }
    let interactive = ["browser_login", "devin-browser", "devin.com", "oauth"];
    ids.iter()
        .find(|id| !interactive.contains(id))
        .map(|id| json!({"methodId": id, "_meta": {"headless": true}}))
}

#[derive(Clone, Debug)]
struct AcpLaunchProfile {
    display_name: String,
    binary: String,
    /// Logical command before host-PATH/package-manager resolution. Instance
    /// launches resolve this against the child environment at process creation.
    process_binary: String,
    args: Vec<String>,
    env: Vec<(&'static str, &'static str)>,
}

fn executable_override(keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        std::env::var(key)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })
}

pub(crate) type ProviderEnvironment = Vec<(String, String)>;

pub(crate) fn provider_environment_value<'a>(
    environment: &'a [(String, String)],
    key: &str,
) -> Option<&'a str> {
    environment
        .iter()
        .rev()
        .find(|(candidate, _)| {
            if cfg!(windows) {
                candidate.eq_ignore_ascii_case(key)
            } else {
                candidate == key
            }
        })
        .map(|(_, value)| value.as_str())
}

fn provider_path_environment_value<'a>(environment: &'a [(String, String)]) -> Option<&'a str> {
    for key in ["PATH", "Path", "path"] {
        if let Some((_, value)) = environment.iter().find(|(candidate, _)| candidate == key) {
            return Some(value.as_str());
        }
    }
    None
}

fn trim_path_entry(entry: &str) -> &str {
    entry.trim().trim_matches('"')
}

fn provider_path_entries(environment: &[(String, String)]) -> Vec<PathBuf> {
    let Some(value) = provider_path_environment_value(environment) else {
        return if cfg!(windows) {
            Vec::new()
        } else {
            vec![PathBuf::from("/usr/bin"), PathBuf::from("/bin")]
        };
    };
    if value.is_empty() {
        return Vec::new();
    }
    value
        .split(if cfg!(windows) { ';' } else { ':' })
        .map(trim_path_entry)
        .filter(|entry| !entry.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn dedupe_strings(values: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for value in values {
        if !out.iter().any(|existing| existing == &value) {
            out.push(value);
        }
    }
    out
}

#[cfg(windows)]
fn windows_executable_names_in_environment(binary: &str, environment: &[(String, String)]) -> Vec<String> {
    let extensions = parse_provider_windows_path_extensions(
        provider_environment_value(environment, "PATHEXT").unwrap_or_default(),
    );
    let direct = [".COM", ".EXE", ".BAT", ".CMD"];
    let extension = std::path::Path::new(binary)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| format!(".{}", extension.to_ascii_uppercase()))
        .unwrap_or_default();
    if !extension.is_empty()
        && (extensions.iter().any(|candidate| candidate == &extension)
            || direct.iter().any(|candidate| candidate == &extension))
    {
        let stem = &binary[..binary.len() - extension.len()];
        return dedupe_strings(vec![
            binary.to_string(),
            format!("{stem}{extension}"),
            format!("{stem}{}", extension.to_ascii_lowercase()),
        ]);
    }
    let mut names = Vec::new();
    for extension in extensions {
        names.push(format!("{binary}{extension}"));
        names.push(format!("{binary}{}", extension.to_ascii_lowercase()));
    }
    dedupe_strings(names)
}

fn executable_names_in_environment(binary: &str, environment: &[(String, String)]) -> Vec<String> {
    #[cfg(windows)]
    {
        windows_executable_names_in_environment(binary, environment)
    }
    #[cfg(not(windows))]
    {
        let _ = environment;
        vec![binary.to_string()]
    }
}

fn executable_file_in_environment(
    path: &std::path::Path,
    environment: &[(String, String)],
) -> bool {
    #[cfg(windows)]
    {
        let extensions = parse_provider_windows_path_extensions(
            provider_environment_value(environment, "PATHEXT").unwrap_or_default(),
        );
        return provider_executable_file_with_extensions(path, &extensions);
    }
    #[cfg(not(windows))]
    {
        let _ = environment;
        crate::process_command::provider_executable_file(path)
    }
}

fn lookup_stat_path(path: &std::path::Path, cwd: Option<&std::path::Path>) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else if let Some(cwd) = cwd {
        cwd.join(path)
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

#[cfg(windows)]
fn normalized_lookup_directory(path: &std::path::Path, base_cwd: &std::path::Path) -> String {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base_cwd.join(path)
    };
    let mut text = absolute.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    while text.len() > 3 && text.ends_with('\\') {
        text.pop();
    }
    text
}

/// Resolve a provider executable against the exact child environment instead
/// of the backend process PATH. The returned path keeps relative qualified
/// commands relative so the spawned child resolves them in its launch cwd.
pub(crate) fn resolve_executable_in_environment(
    binary: &str,
    environment: &[(String, String)],
    cwd: Option<&std::path::Path>,
) -> Option<PathBuf> {
    let names = executable_names_in_environment(binary, environment);
    let qualified = binary.contains('/') || binary.contains(char::from(92));
    if qualified {
        for name in names {
            let launch_path = PathBuf::from(&name);
            let stat_path = lookup_stat_path(&launch_path, cwd);
            if executable_file_in_environment(&stat_path, environment) {
                return Some(launch_path);
            }
        }
        return None;
    }

    #[cfg(windows)]
    let lookup_cwd = cwd
        .map(|path| path.to_path_buf())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    #[cfg(windows)]
    let excluded_cwd = normalized_lookup_directory(&lookup_cwd, &lookup_cwd);
    for directory in provider_path_entries(environment) {
        #[cfg(windows)]
        if normalized_lookup_directory(&directory, &lookup_cwd) == excluded_cwd {
            continue;
        }
        for name in &names {
            let candidate = directory.join(name);
            let stat_path = lookup_stat_path(&candidate, cwd);
            if executable_file_in_environment(&stat_path, environment) {
                return Some(candidate);
            }
        }
    }
    None
}

pub(crate) struct CursorAgentInvocation {
    pub(crate) binary: String,
    pub(crate) argument_prefix: Vec<String>,
}

struct CursorCommandPathParts {
    directory: String,
    extension: String,
    has_directory: bool,
    stem: String,
}

fn split_cursor_command_path(command: &str) -> CursorCommandPathParts {
    let trimmed = command.trim();
    let separator = trimmed
        .rfind('/')
        .into_iter()
        .chain(trimmed.rfind(char::from(92)))
        .max();
    let has_directory = separator.is_some();
    let directory = separator
        .map(|index| trimmed[..=index].to_string())
        .unwrap_or_default();
    let filename = separator
        .map(|index| &trimmed[index + 1..])
        .unwrap_or(trimmed);
    let extension = std::path::Path::new(filename)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| format!(".{extension}"))
        .unwrap_or_default();
    let stem = if extension.is_empty() {
        filename.to_ascii_lowercase()
    } else {
        filename[..filename.len() - extension.len()].to_ascii_lowercase()
    };
    CursorCommandPathParts {
        directory,
        extension,
        has_directory,
        stem,
    }
}

fn cursor_realpath(command: &str) -> String {
    std::fs::canonicalize(command)
        .ok()
        .map(|path| {
            let text = path.to_string_lossy().into_owned();
            text.strip_prefix(r"\\?\").unwrap_or(&text).to_string()
        })
        .unwrap_or_else(|| command.to_string())
}

fn cursor_windows_sibling_extensions() -> [&'static str; 4] {
    [".exe", ".cmd", ".bat", ".ps1"]
}

fn cursor_sibling_name_candidates(parts: &CursorCommandPathParts, binary: &str) -> Vec<String> {
    let windows_style = cfg!(windows)
        || parts.directory.contains(char::from(92))
        || cursor_windows_sibling_extensions()
            .iter()
            .any(|extension| parts.extension.eq_ignore_ascii_case(extension));
    if windows_style {
        return cursor_windows_sibling_extensions()
            .iter()
            .map(|extension| format!("{binary}{extension}"))
            .collect();
    }
    let mut names = Vec::new();
    if !parts.extension.is_empty() {
        names.push(format!("{binary}{}", parts.extension));
    }
    if !names.iter().any(|name| name == binary) {
        names.push(binary.to_string());
    }
    names
}

fn resolve_cursor_sibling_command(
    parts: &CursorCommandPathParts,
    binary: &str,
) -> Option<String> {
    if parts.directory.is_empty() {
        return None;
    }
    for name in cursor_sibling_name_candidates(parts, binary) {
        let candidate = format!("{}{name}", parts.directory);
        if std::path::Path::new(&candidate).exists() {
            return Some(candidate);
        }
    }
    None
}

fn cursor_owned_launcher_directory(directory: &str) -> bool {
    let normalized = directory.replace(char::from(92), "/").to_ascii_lowercase();
    normalized.contains("/cursor.app/")
        || normalized.contains("/programs/cursor/")
        || normalized.contains("/cursor/resources/app/")
        || normalized.contains("/cursor-agent/")
}

fn resolve_trusted_cursor_legacy_sibling(parts: &CursorCommandPathParts) -> Option<String> {
    cursor_owned_launcher_directory(&parts.directory)
        .then(|| resolve_cursor_sibling_command(parts, "agent"))
        .flatten()
}

fn resolve_windows_localappdata_cursor_agent() -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let local_app_data = std::env::var("LOCALAPPDATA")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("USERPROFILE")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .map(|profile| format!(r"{profile}\AppData\Local"))
        })?;
    for relative in [
        r"cursor-agent\cursor-agent.exe",
        r"cursor-agent\agent.exe",
        r"cursor-agent\cursor-agent.cmd",
        r"cursor-agent\agent.cmd",
        r"cursor-agent\cursor-agent.ps1",
        r"cursor-agent\agent.ps1",
    ] {
        let candidate = std::path::Path::new(&local_app_data).join(relative);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

fn resolve_cursor_agent_binary(binary_path: Option<&str>) -> String {
    let configured = binary_path
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(configured) = configured {
        if configured != "agent" && configured != "cursor-agent" {
            return configured.to_string();
        }
    }
    if resolve_executable_on_path("cursor-agent").is_some() {
        return "cursor-agent".to_string();
    }
    resolve_windows_localappdata_cursor_agent().unwrap_or_else(|| "cursor-agent".to_string())
}

fn resolve_cursor_editor_invocation(command: &str) -> Option<CursorAgentInvocation> {
    let parts = split_cursor_command_path(command);
    if parts.stem != "cursor" {
        return None;
    }
    if !parts.has_directory {
        if resolve_executable_on_path("cursor-agent").is_some() {
            return Some(CursorAgentInvocation {
                binary: "cursor-agent".to_string(),
                argument_prefix: Vec::new(),
            });
        }
        if let Some(cursor_path) = resolve_executable_on_path(command) {
            let cursor_path = cursor_realpath(&cursor_path.to_string_lossy());
            let cursor_parts = split_cursor_command_path(&cursor_path);
            if let Some(sibling) = resolve_cursor_sibling_command(&cursor_parts, "cursor-agent")
                .or_else(|| resolve_trusted_cursor_legacy_sibling(&cursor_parts))
            {
                return Some(CursorAgentInvocation {
                    binary: sibling,
                    argument_prefix: Vec::new(),
                });
            }
        }
        return Some(CursorAgentInvocation {
            binary: command.to_string(),
            argument_prefix: vec!["agent".to_string()],
        });
    }

    let real_command = cursor_realpath(command);
    let real_parts = split_cursor_command_path(&real_command);
    if let Some(sibling) = resolve_cursor_sibling_command(&real_parts, "cursor-agent") {
        return Some(CursorAgentInvocation {
            binary: sibling,
            argument_prefix: Vec::new(),
        });
    }
    if resolve_executable_on_path("cursor-agent").is_some() {
        return Some(CursorAgentInvocation {
            binary: "cursor-agent".to_string(),
            argument_prefix: Vec::new(),
        });
    }
    if let Some(sibling) = resolve_trusted_cursor_legacy_sibling(&real_parts) {
        return Some(CursorAgentInvocation {
            binary: sibling,
            argument_prefix: Vec::new(),
        });
    }
    Some(CursorAgentInvocation {
        binary: command.to_string(),
        argument_prefix: vec!["agent".to_string()],
    })
}

/// Resolve Cursor's editor launcher/agent shim split before process creation.
/// `provider_process_command` still owns shell wrapping for `.cmd`/`.ps1`.
pub(crate) fn resolve_cursor_agent_invocation(binary_path: Option<&str>) -> CursorAgentInvocation {
    let binary = resolve_cursor_agent_binary(binary_path);
    resolve_cursor_editor_invocation(&binary).unwrap_or(CursorAgentInvocation {
        binary,
        argument_prefix: Vec::new(),
    })
}

pub(crate) fn provider_process_command(binary: &str) -> Command {
    provider_process_command_with_prefix(binary, &[])
}

fn apply_command_environment(command: &mut Command, environment: &[(String, String)]) {
    command.env_clear();
    for (key, value) in environment {
        command.env(key, value);
    }
}

fn provider_process_command_with_prefix_lookup(
    binary: &str,
    argument_prefix: &[String],
    environment: Option<&[(String, String)]>,
    cwd: Option<&std::path::Path>,
) -> Command {
    let resolved = match environment {
        Some(env) => resolve_provider_executable_in_environment(binary, env, cwd),
        None => resolve_executable_on_path(binary),
    }
    .map(|path| path.to_string_lossy().into_owned())
    .unwrap_or_else(|| binary.to_string());
    let binary = resolved.as_str();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let ext = std::path::Path::new(binary)
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let mut command = if ext == "cmd" || ext == "bat" {
            let shell = environment
                .and_then(|env| provider_environment_value(env, "ComSpec"))
                .map(str::to_string)
                .or_else(|| std::env::var("ComSpec").ok())
                .unwrap_or_else(|| "cmd.exe".into());
            let mut command = Command::new(shell);
            command.args(["/d", "/s", "/c", "call"]).arg(binary);
            command
        } else if ext == "ps1" {
            let mut command = Command::new("powershell.exe");
            command.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"]).arg(binary);
            command
        } else {
            Command::new(binary)
        };
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
        command.args(argument_prefix);
        if let Some(environment) = environment {
            apply_command_environment(&mut command, environment);
        }
        command
    }
    #[cfg(not(windows))]
    {
        let mut command = Command::new(binary);
        command.args(argument_prefix);
        if let Some(environment) = environment {
            apply_command_environment(&mut command, environment);
        }
        command
    }
}

fn provider_process_command_with_prefix(binary: &str, argument_prefix: &[String]) -> Command {
    provider_process_command_with_prefix_lookup(binary, argument_prefix, None, None)
}

pub(crate) fn provider_process_command_with_prefix_in_environment(
    binary: &str,
    argument_prefix: &[String],
    environment: &[(String, String)],
    cwd: Option<&std::path::Path>,
) -> Command {
    provider_process_command_with_prefix_lookup(binary, argument_prefix, Some(environment), cwd)
}

pub(crate) fn provider_process_command_in_environment(
    binary: &str,
    environment: &[(String, String)],
    cwd: Option<&std::path::Path>,
) -> Command {
    provider_process_command_with_prefix_in_environment(binary, &[], environment, cwd)
}

pub(crate) fn provider_cursor_process_command(binary: &str) -> Command {
    let invocation = resolve_cursor_agent_invocation(Some(binary));
    provider_process_command_with_prefix(&invocation.binary, &invocation.argument_prefix)
}

pub(crate) fn provider_cursor_process_command_in_environment(
    binary: &str,
    environment: &[(String, String)],
    cwd: Option<&std::path::Path>,
) -> Command {
    let invocation = resolve_cursor_agent_invocation(Some(binary));
    provider_process_command_with_prefix_in_environment(
        &invocation.binary,
        &invocation.argument_prefix,
        environment,
        cwd,
    )
}

pub(crate) fn provider_process_command_for_provider(provider: &str, binary: &str) -> Command {
    if provider == "cursor" {
        provider_cursor_process_command(binary)
    } else {
        provider_process_command(binary)
    }
}

pub(crate) fn provider_process_environment_for_instance(
    driver: &str,
    instance_id: Option<&str>,
) -> Result<ProviderEnvironment, WsErr> {
    let settings = crate::server_settings::current();
    if let Some(instance) =
        crate::provider_instances::resolve_instance(&settings, instance_id, Some(driver))
    {
        return crate::provider_cache::provider_process_environment(&instance).map_err(|cause| {
            err(format!(
                "Failed to prepare the private provider account home. {cause}"
            ))
        });
    }
    Ok(crate::provider_env::sanitized_provider_environment())
}

pub(crate) fn provider_process_command_for_provider_instance(
    provider: &str,
    binary: &str,
    instance_id: Option<&str>,
    cwd: Option<&std::path::Path>,
) -> Result<Command, WsErr> {
    let environment = provider_process_environment_for_instance(provider, instance_id)?;
    if provider == "cursor" {
        Ok(provider_cursor_process_command_in_environment(
            binary,
            &environment,
            cwd,
        ))
    } else {
        Ok(provider_process_command_in_environment(
            binary,
            &environment,
            cwd,
        ))
    }
}

/// Apply the provider account boundary to a real child launch. This is the
/// runtime counterpart of upstream's provider process/child environment
/// composition: each adapter keeps its credential filtering contract, Synara
/// and native injection keys do not leak, and account-isolated instances
/// receive their prepared private home before spawn.
pub(crate) fn apply_provider_instance_process_environment(
    command: &mut Command,
    driver: &str,
    instance_id: Option<&str>,
) -> Result<(), WsErr> {
    let environment = provider_process_environment_for_instance(driver, instance_id)?;
    apply_command_environment(command, &environment);
    Ok(())
}

/// Package-manager global bin locations used by provider CLIs when the shell
/// that launched Synara did not export the user's interactive PATH.
fn package_manager_binary_dirs_in_environment(environment: &[(String, String)]) -> Vec<PathBuf> {
    if cfg!(windows) {
        let mut dirs = Vec::new();
        let user_profile = provider_environment_value(environment, "USERPROFILE").map(str::trim);
        if let Some(profile) = user_profile.filter(|value| !value.is_empty()) {
            let profile = PathBuf::from(profile);
            dirs.push(profile.join(".bun/bin"));
            dirs.push(profile.join("scoop/shims"));
            dirs.push(profile.join(".local/bin"));
            dirs.push(profile.join(".volta/bin"));
        }
        let local_app_data = provider_environment_value(environment, "LOCALAPPDATA")
            .map(str::to_string)
            .or_else(|| {
                user_profile
                    .filter(|value| !value.is_empty())
                    .map(|profile| format!(r"{profile}\AppData\Local"))
            });
        if let Some(local_app_data) = local_app_data {
            let local_app_data = PathBuf::from(local_app_data);
            dirs.push(local_app_data.join("pnpm"));
            dirs.push(local_app_data.join("mise/shims"));
            dirs.push(local_app_data.join("Yarn/bin"));
        }
        if let Some(pnpm_home) = provider_environment_value(environment, "PNPM_HOME") {
            dirs.push(PathBuf::from(pnpm_home));
        }
        let roaming_app_data = provider_environment_value(environment, "APPDATA")
            .map(str::to_string)
            .or_else(|| {
                user_profile
                    .filter(|value| !value.is_empty())
                    .map(|profile| format!(r"{profile}\AppData\Roaming"))
            });
        if let Some(roaming_app_data) = roaming_app_data {
            dirs.push(PathBuf::from(roaming_app_data).join("npm"));
        }
        if let Some(chocolatey) = provider_environment_value(environment, "ChocolateyInstall") {
            dirs.push(PathBuf::from(chocolatey).join("bin"));
        } else {
            dirs.push(PathBuf::from(r"C:\ProgramData\chocolatey\bin"));
        }
        return dirs;
    }

    let mut dirs = vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/home/linuxbrew/.linuxbrew/bin"),
        PathBuf::from("/opt/local/bin"),
    ];
    if let Some(home) = provider_environment_value(environment, "HOME").map(PathBuf::from) {
        for rel in [
            ".bun/bin",
            ".local/bin",
            "bin",
            ".npm-global/bin",
            ".volta/bin",
            ".asdf/shims",
            ".local/share/mise/shims",
            ".proto/shims",
            ".deno/bin",
            ".local/share/pnpm",
            "Library/pnpm",
            ".yarn/bin",
        ] {
            dirs.push(home.join(rel));
        }
        if let Ok(entries) = std::fs::read_dir(home.join(".nvm/versions/node")) {
            for entry in entries.flatten() {
                if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    dirs.push(entry.path().join("bin"));
                }
            }
        }
        for fnm_root in [
            home.join("Library/Application Support/fnm/node-versions"),
            home.join(".local/share/fnm/node-versions"),
        ] {
            if let Ok(entries) = std::fs::read_dir(fnm_root) {
                for entry in entries.flatten() {
                    if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                        dirs.push(entry.path().join("installation/bin"));
                    }
                }
            }
        }
    }
    if let Some(pnpm_home) = provider_environment_value(environment, "PNPM_HOME") {
        dirs.push(PathBuf::from(pnpm_home));
    }
    if let Some(prefix) = provider_environment_value(environment, "npm_config_prefix") {
        dirs.push(PathBuf::from(prefix).join("bin"));
    }
    dirs
}

fn package_manager_binary_dirs() -> Vec<PathBuf> {
    let environment = std::env::vars().collect::<Vec<_>>();
    package_manager_binary_dirs_in_environment(&environment)
}

fn resolve_provider_executable_in_environment(
    binary: &str,
    environment: &[(String, String)],
    cwd: Option<&std::path::Path>,
) -> Option<PathBuf> {
    if let Some(resolved) = resolve_executable_in_environment(binary, environment, cwd) {
        return Some(resolved);
    }
    if binary.contains('/') || binary.contains(char::from(92)) {
        return None;
    }
    let names = executable_names_in_environment(binary, environment);
    if !cfg!(windows) && matches!(binary, "devin" | "droid" | "omp") {
        if let Some(home) = provider_environment_value(environment, "HOME") {
            let candidate = PathBuf::from(home).join(".local/bin").join(binary);
            let stat_path = lookup_stat_path(&candidate, cwd);
            if executable_file_in_environment(&stat_path, environment) {
                return Some(candidate);
            }
        }
    }
    if binary == "devin" && !cfg!(windows) {
        for candidate in [
            PathBuf::from("/opt/homebrew/bin/devin"),
            PathBuf::from("/usr/local/bin/devin"),
        ] {
            let stat_path = lookup_stat_path(&candidate, cwd);
            if executable_file_in_environment(&stat_path, environment) {
                return Some(candidate);
            }
        }
    }
    let mut directories = package_manager_binary_dirs_in_environment(environment);
    if binary == "devin" && cfg!(windows) {
        if let Some(local_app_data) = provider_environment_value(environment, "LOCALAPPDATA")
            .map(str::to_string)
            .or_else(|| {
                provider_environment_value(environment, "USERPROFILE")
                    .map(|profile| format!(r"{profile}\AppData\Local"))
            })
        {
            directories.insert(0, PathBuf::from(&local_app_data).join("devin/bin"));
            directories.insert(0, PathBuf::from(&local_app_data).join("devin/cli/bin"));
        }
    }
    for directory in directories {
        for name in &names {
            let candidate = directory.join(name);
            let stat_path = lookup_stat_path(&candidate, cwd);
            if executable_file_in_environment(&stat_path, environment) {
                return Some(candidate);
            }
        }
    }
    None
}

fn resolve_provider_binary(
    default_binary: &str,
    override_keys: &[&str],
    home_relative_candidates: &[&str],
) -> String {
    if let Some(path) = executable_override(override_keys) {
        return path;
    }
    if executable_on_path(default_binary) {
        #[cfg(windows)]
        if let Some(path) = resolve_executable_on_path(default_binary) {
            return path.to_string_lossy().into_owned();
        }
        return default_binary.to_string();
    }
    if let Some(home) = std::env::var_os("HOME") {
        for relative in home_relative_candidates {
            let candidate = PathBuf::from(&home).join(relative);
            if is_executable_file(&candidate) {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    for dir in package_manager_binary_dirs() {
        let candidate = dir.join(default_binary);
        if is_executable_file(&candidate) {
            return candidate.to_string_lossy().into_owned();
        }
    }
    default_binary.to_string()
}

fn default_binary_for_instance_driver(driver: &str) -> Option<&'static str> {
    match driver {
        "devin" | "devinCloud" => Some("devin"),
        "omp" => Some("omp"),
        "cursor" => Some("cursor-agent"),
        "grok" => Some("grok"),
        "droid" => Some("droid"),
        "opencode" => Some("opencode"),
        "pi" => Some("pi"),
        "codex" => Some("codex"),
        "commandcode" => Some(if cfg!(windows) { "cmdc" } else { "cmd" }),
        "antigravity" => Some("agy"),
        _ => None,
    }
}

/// Effective binary override for one provider instance. Legacy provider-level
/// settings are already present in the derived default instance config;
/// non-default instances stay isolated from them upstream. Writing the stock
/// binary name into Settings is descriptive, not a custom executable boundary.
pub(crate) fn provider_instance_binary_path(
    driver: &str,
    instance_id: Option<&str>,
) -> Option<String> {
    let settings = crate::server_settings::current();
    let instance =
        crate::provider_instances::resolve_instance(&settings, instance_id, Some(driver))?;
    instance
        .config
        .get("binaryPath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .filter(|value| default_binary_for_instance_driver(driver) != Some(*value))
        .map(str::to_string)
}

pub(crate) fn provider_instance_launch_options_fingerprint(
    driver: &str,
    instance_id: Option<&str>,
) -> String {
    let settings = crate::server_settings::current();
    crate::provider_instances::resolve_instance(&settings, instance_id, Some(driver))
        .map(|instance| crate::provider_instances::instance_launch_options_fingerprint(&instance))
        .unwrap_or_default()
}

fn apply_provider_instance_binary_path(
    launch: &mut AcpLaunchProfile,
    driver: &str,
    instance_id: Option<&str>,
) {
    if driver == "acp" {
        return;
    }
    if let Some(binary) = provider_instance_binary_path(driver, instance_id) {
        launch.process_binary = binary.clone();
        launch.binary = binary;
    }
}

fn devin_traits_requested(model_selection: &Value) -> bool {
    model_selection
        .pointer("/options/reasoningEffort")
        .and_then(Value::as_str)
        .is_some()
        || model_selection
            .pointer("/options/fastMode")
            .and_then(Value::as_bool)
            .is_some()
        || model_selection
            .pointer("/options/thinking")
            .and_then(Value::as_bool)
            .is_some()
        || model_selection
            .pointer("/options/contextWindow")
            .and_then(Value::as_str)
            .is_some()
}

fn resolve_devin_runtime_variant(model: &str, model_selection: &Value) -> Option<String> {
    if !devin_traits_requested(model_selection) {
        return None;
    }
    let discovery = crate::provider_cache::devin_discovery_result_for_instance(
        model_selection.get("instanceId").and_then(Value::as_str),
    );
    let normalized_model = model.to_ascii_lowercase();
    let family = discovery
        .get("models")
        .and_then(Value::as_array)?
        .iter()
        .find(|candidate| {
            let slug = candidate
                .get("slug")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            slug == normalized_model
                || candidate
                    .get("modelVariants")
                    .and_then(Value::as_array)
                    .is_some_and(|variants| {
                        variants.iter().any(|variant| {
                            variant.get("model").and_then(Value::as_str) == Some(model)
                        })
                    })
        })?;
    let effort = model_selection
        .pointer("/options/reasoningEffort")
        .and_then(Value::as_str);
    let fast = model_selection
        .pointer("/options/fastMode")
        .and_then(Value::as_bool);
    let thinking = model_selection
        .pointer("/options/thinking")
        .and_then(Value::as_bool);
    let context = model_selection
        .pointer("/options/contextWindow")
        .and_then(Value::as_str);
    family
        .get("modelVariants")
        .and_then(Value::as_array)?
        .iter()
        .find_map(|variant| {
            if let Some(effort) = effort {
                if variant.get("reasoningEffort").and_then(Value::as_str) != Some(effort) {
                    return None;
                }
            }
            if let Some(fast) = fast {
                if variant.get("fastMode").and_then(Value::as_bool) != Some(fast) {
                    return None;
                }
            }
            if let Some(thinking) = thinking {
                if variant.get("thinking").and_then(Value::as_bool) != Some(thinking) {
                    return None;
                }
            }
            if let Some(context) = context {
                if variant.get("contextWindow").and_then(Value::as_str) != Some(context) {
                    return None;
                }
            }
            variant
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
}

fn apply_devin_model_config_options(
    rpc: &mut Rpc,
    session_id: &str,
    model_selection: &Value,
    selected_model: Option<&str>,
) -> Result<(), WsErr> {
    let options = model_selection
        .get("options")
        .cloned()
        .unwrap_or(Value::Null);
    let pairing = selected_model.is_some_and(|model| model.contains("-sidekick-"));
    let thought = options
        .get("thought_level")
        .and_then(Value::as_str)
        .or_else(|| {
            pairing
                .then(|| options.get("reasoningEffort").and_then(Value::as_str))
                .flatten()
        })
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(value) = thought {
        if !matches!(value, "low" | "medium" | "high" | "xhigh" | "max") {
            return Err(err(format!(
                "Devin does not advertise '{value}' for the 'thought_level' config option."
            )));
        }
        rpc.call(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "thought_level", "value": value}),
        )
        .map_err(|e| {
            err(format!(
                "Devin could not apply thought_level '{value}': {}",
                e.0
            ))
        })?;
    }
    let speed = options
        .get("speed")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(value) = speed {
        if !matches!(value, "standard" | "ultrafast") {
            return Err(err(format!(
                "Devin does not advertise '{value}' for the 'speed' config option."
            )));
        }
        rpc.call(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "speed", "value": value}),
        )
        .map_err(|e| err(format!("Devin could not apply speed '{value}': {}", e.0)))?;
    }
    Ok(())
}

fn resolve_devin_selected_model(model_selection: &Value) -> Option<String> {
    let model = model_selection.get("model").and_then(Value::as_str)?.trim();
    if model.is_empty() {
        return None;
    }
    if let Some(canonical) =
        crate::provider_cache::canonical_devin_pairing_model(model, model_selection)
    {
        return Some(canonical);
    }
    if let Some(resolved) = resolve_devin_runtime_variant(model, model_selection) {
        return Some(resolved);
    }
    // Unknown swe-family selections (retired generations like swe-1-7, typos)
    // fall back to SWE 2.1 Max instead of passing a dead model to the CLI.
    // Non-swe models pass through: they are direct catalog model_uids that
    // need no resolution.
    if model.starts_with("swe") {
        return Some("swe-2-1-max".to_string());
    }
    Some(model.to_string())
}

fn selected_acp_model(provider: &str, model_selection: &Value) -> Option<String> {
    if provider == "devinCloud" {
        // `devin acp --cloud` delegates model choice to the cloud account;
        // the CLI explicitly ignores --model there.
        return None;
    }
    if provider == "devin" {
        return resolve_devin_selected_model(model_selection);
    }
    model_selection
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn model_args(provider: &str, model: Option<&str>) -> Vec<String> {
    let Some(model) = model.map(str::trim).filter(|value| !value.is_empty()) else {
        return Vec::new();
    };
    match provider {
        "devin" => vec!["--model".into(), model.into()],
        "grok" | "droid" => vec!["-m".into(), model.into()],
        "copilot" => vec!["--model".into(), model.into()],
        _ => Vec::new(),
    }
}


fn devin_instance_config(provider: &str, instance_id: Option<&str>) -> Option<Value> {
    let settings = crate::server_settings::current();
    crate::provider_instances::resolve_instance(&settings, instance_id, Some(provider))
        .map(|instance| instance.config)
}

fn devin_config_string<'a>(config: &'a Value, key: &str) -> Option<&'a str> {
    config
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn acp_launch_key(
    provider: &str,
    instance_id: Option<&str>,
    model: Option<&str>,
    runtime_mode: &str,
    cwd: &str,
) -> String {
    let launch_instance_id = instance_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(provider);
    // Devin and generic ACP models are runtime config, not spawn-fixed
    // identity: both switch live through session config options.
    let launch_model_key = if provider == "devin" || provider == "acp" {
        ""
    } else {
        model.unwrap_or("")
    };
    let auto_engine = crate::server_settings::current()
        .get("autoEngine")
        .and_then(Value::as_str)
        .unwrap_or("native")
        .to_string();
    let binary_key = provider_instance_binary_path(provider, instance_id).unwrap_or_default();
    let launch_options_key = provider_instance_launch_options_fingerprint(provider, instance_id);
    format!(
        "{provider}|{launch_instance_id}|{launch_model_key}|{runtime_mode}|{auto_engine}|{binary_key}|{launch_options_key}|{cwd}"
    )
}

/// Apply the spawn-time Devin CLI configuration exposed by provider instances.
/// Upstream evidence: `devin acp --help` documents --cloud, --process-model,
/// --agent-type and --refusal-fallback; sandbox and verbosity are environment
/// variables, not CLI flags. Cloud ignores local agent type/process model and
/// the local sandbox, so those combinations are rejected before spawning.
fn apply_devin_instance_launch(
    launch: &mut AcpLaunchProfile,
    provider: &str,
    instance_id: Option<&str>,
    model: Option<&str>,
) -> Result<(), WsErr> {
    if !matches!(provider, "devin" | "devinCloud") {
        return Ok(());
    }
    let empty = json!({});
    let config = devin_instance_config(provider, instance_id).unwrap_or(empty);
    let execution = devin_config_string(&config, "execution").unwrap_or(if provider == "devinCloud" {
        "cloud"
    } else {
        "local"
    });
    if !matches!(execution, "local" | "cloud") {
        return Err(err("Devin execution must be `local` or `cloud`."));
    }
    let process_model = devin_config_string(&config, "processModel");
    if let Some(value) = process_model {
        if !matches!(value, "in-process" | "daemon") {
            return Err(err("Devin processModel must be `in-process` or `daemon`."));
        }
    }
    let agent_type = devin_config_string(&config, "agentType");
    if let Some(value) = agent_type {
        if !matches!(value, "default" | "review" | "codemap" | "summarizer") {
            return Err(err(
                "Devin agentType must be `default`, `review`, `codemap`, or `summarizer`.",
            ));
        }
    }
    let sandbox = config
        .get("sandbox")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if execution == "cloud" {
        if agent_type.is_some_and(|value| value != "default") {
            return Err(err(
                "Devin Cloud ignores --agent-type; remove it or use local execution.",
            ));
        }
        if process_model.is_some() {
            return Err(err(
                "Devin Cloud sessions do not use a local process model; remove it or use local execution.",
            ));
        }
        if sandbox {
            return Err(err(
                "Devin Cloud sessions run remotely; the local exec sandbox does not apply.",
            ));
        }
    }

    let mut args = vec!["acp".to_string()];
    if execution == "cloud" {
        args.push("--cloud".into());
    } else if let Some(model) = model.map(str::trim).filter(|value| !value.is_empty()) {
        args.push("--model".into());
        args.push(model.to_string());
    }
    if let Some(value) = process_model {
        args.push("--process-model".into());
        args.push(value.to_string());
    }
    if let Some(value) = agent_type.filter(|value| *value != "default") {
        args.push("--agent-type".into());
        args.push(value.to_string());
    }
    if let Some(fallbacks) = config.get("refusalFallback").and_then(Value::as_array) {
        for fallback in fallbacks.iter().filter_map(Value::as_str).map(str::trim).filter(|v| !v.is_empty()) {
            args.push("--refusal-fallback".into());
            args.push(fallback.to_string());
        }
    }
    launch.args = args;
    if execution != "cloud" && sandbox {
        launch.env.push(("DEVIN_SANDBOX", "1"));
    }
    if let Some(verbosity) = devin_config_string(&config, "verbosity") {
        let level = match verbosity {
            "quiet" => Some("0"),
            "compact" => Some("1"),
            "detailed" => Some("2"),
            "verbose" => Some("3"),
            _ => None,
        };
        let Some(level) = level else {
            return Err(err(
                "Devin verbosity must be `quiet`, `compact`, `detailed`, or `verbose`.",
            ));
        };
        launch.env.push(("DEVIN_VERBOSITY", level));
    }
    Ok(())
}

fn normalize_devin_fast_context_update(provider: &str, update: &mut Value) {
    if !matches!(provider, "devin" | "devinCloud") {
        return;
    }
    if update.get("sessionUpdate").and_then(Value::as_str) != Some("tool_call") {
        return;
    }
    if update
        .get("_meta")
        .and_then(|meta| meta.get("cognition.ai/inferenceToolName"))
        .and_then(Value::as_str)
        != Some("find_code_context")
    {
        return;
    }
    let Some(title) = update.get("title").and_then(Value::as_str) else {
        return;
    };
    if title.is_empty() || title.starts_with("Fast Context") {
        return;
    }
    update["title"] = json!(format!("Fast Context: {title}"));
}

fn acp_launch_profile(
    provider: &str,
    runtime_mode: &str,
    model: Option<&str>,
) -> Option<AcpLaunchProfile> {
    acp_launch_profile_ex(provider, runtime_mode, model, None, &[])
}

fn acp_launch_profile_ex(
    provider: &str,
    runtime_mode: &str,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
    additional_dirs: &[String],
) -> Option<AcpLaunchProfile> {
    let (display_name, default_binary, override_keys, home_candidates, mut args, env) =
        match provider {
            "devin" => (
                "Devin",
                "devin".to_string(),
                &["SYNARA_DEVIN_CLI", "DEVIN_BINARY_PATH"][..],
                &[".local/bin/devin", ".devin/bin/devin"][..],
                vec!["acp".to_string()],
                Vec::new(),
            ),
            "devinCloud" => (
                "Devin Cloud",
                "devin".to_string(),
                &["SYNARA_DEVIN_CLI", "DEVIN_BINARY_PATH"][..],
                &[".local/bin/devin", ".devin/bin/devin"][..],
                vec!["acp".to_string(), "--cloud".to_string()],
                Vec::new(),
            ),
            "omp" => (
                "Oh My Pi",
                "omp".to_string(),
                &["SYNARA_OMP_CLI", "OMP_BINARY_PATH"][..],
                &[".local/bin/omp"][..],
                vec!["acp".to_string()],
                Vec::new(),
            ),
            "cursor" => (
                "Cursor",
                "cursor-agent".to_string(),
                &[
                    "SYNARA_CURSOR_CLI",
                    "CURSOR_AGENT_BINARY_PATH",
                    "CURSOR_BINARY_PATH",
                ][..],
                &[".local/bin/cursor-agent"][..],
                vec!["acp".to_string()],
                vec![("NO_BROWSER", "true"), ("BROWSER", "www-browser")],
            ),
            "grok" => (
                "Grok",
                "grok".to_string(),
                &["SYNARA_GROK_CLI", "GROK_BINARY_PATH"][..],
                &[".local/bin/grok"][..],
                vec![
                    "--permission-mode".into(),
                    "default".into(),
                    "agent".into(),
                    "--no-leader".into(),
                ],
                Vec::new(),
            ),
            "droid" => (
                "Factory Droid",
                "droid".to_string(),
                &["SYNARA_DROID_CLI", "DROID_BINARY_PATH"][..],
                &[".local/bin/droid"][..],
                vec!["exec".into(), "--output-format".into(), "acp".into()],
                Vec::new(),
            ),
            "copilot" => (
                "GitHub Copilot",
                "copilot".to_string(),
                &["SYNARA_COPILOT_CLI", "COPILOT_BINARY_PATH"][..],
                &[".local/bin/copilot"][..],
                vec!["--acp".to_string()],
                vec![("NO_BROWSER", "true")],
            ),
            "acp" => {
                let config = crate::server_settings::current()
                    .get("providers")
                    .and_then(|providers| providers.get("acp"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let command = config
                    .get("command")
                    .and_then(Value::as_str)
                    .or_else(|| config.get("binaryPath").and_then(Value::as_str))
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let args = config
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|args| {
                        args.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .filter(|args| !args.is_empty())
                    .unwrap_or_else(|| vec!["acp".to_string()]);
                (
                    "ACP agent",
                    command,
                    &["SYNARA_ACP_CLI", "ACP_BINARY_PATH"][..],
                    &[][..],
                    args,
                    Vec::new(),
                )
            }
            "antigravity" => (
                "Antigravity",
                "agy".to_string(),
                &[
                    "SYNARA_ANTIGRAVITY_CLI",
                    "ANTIGRAVITY_BINARY_PATH",
                    "AGY_BINARY_PATH",
                ][..],
                &[".local/bin/agy"][..],
                vec!["acp".to_string()],
                vec![
                    ("AGY_CLI_DISABLE_AUTO_UPDATE", "true"),
                    ("NO_BROWSER", "true"),
                ],
            ),
            _ => return None,
        };
    if provider == "grok" && runtime_mode == "full-access" {
        args.push("--always-approve".into());
    }
    args.extend(model_args(provider, model));
    if let Some(effort) = reasoning_effort.map(str::trim).filter(|v| !v.is_empty()) {
        match provider {
            "grok" => {
                args.push("--reasoning-effort".into());
                args.push(effort.to_string());
            }
            "droid" => {
                args.push("-r".into());
                args.push(effort.to_string());
            }
            _ => {}
        }
    }
    if provider == "antigravity" {
        if runtime_mode == "auto" {
            // Native Auto is built around agy's terminal sandbox. The flag is
            // a no-op on installations where that sandbox is unavailable.
            args.push("--sandbox".into());
        } else if runtime_mode == "full-access" {
            args.push("--dangerously-skip-permissions".into());
        }
        for dir in additional_dirs {
            args.push("--add-dir".into());
            args.push(dir.clone());
        }
    }
    if provider == "grok" {
        args.push("stdio".into());
    }
    let process_binary = executable_override(override_keys).unwrap_or_else(|| default_binary.clone());
    Some(AcpLaunchProfile {
        display_name: display_name.to_string(),
        binary: resolve_provider_binary(&default_binary, override_keys, home_candidates),
        process_binary,
        args,
        env,
    })
}

/// Resolve the executable path Synara would use for an ACP provider without
/// spawning it. Discovery endpoints share the same override and package-manager
/// fallback logic as turn launch.
pub fn resolve_provider_cli(provider: &str) -> Option<String> {
    acp_launch_profile_ex(provider, "full-access", None, None, &[]).map(|profile| profile.binary)
}

/// Resolve the executable for one provider instance. The resolved instance
/// config is authoritative; otherwise this falls back to the same executable
/// resolution as an unconfigured launch.
pub(crate) fn resolve_provider_cli_for_instance(
    provider: &str,
    instance_id: Option<&str>,
) -> Option<String> {
    provider_instance_binary_path(provider, instance_id).or_else(|| {
        acp_launch_profile_ex(provider, "full-access", None, None, &[])
            .map(|profile| profile.process_binary)
    })
}

fn flatten_acp_config_options(options: &Value) -> Vec<Value> {
    let mut flattened = Vec::new();
    let Some(entries) = options.as_array() else {
        return flattened;
    };
    for entry in entries {
        if entry.get("value").and_then(Value::as_str).is_some() {
            flattened.push(entry.clone());
        } else if let Some(nested) = entry.get("options").and_then(Value::as_array) {
            for option in nested {
                if option.get("value").and_then(Value::as_str).is_some() {
                    flattened.push(option.clone());
                }
            }
        }
    }
    flattened
}

fn find_acp_select_config<'a>(options: &'a [Value], id: &str, category: &str) -> Option<&'a Value> {
    options.iter().find(|option| {
        option
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("select")
            == "select"
            && (option.get("id").and_then(Value::as_str) == Some(id)
                || option.get("category").and_then(Value::as_str) == Some(category))
    })
}

fn acp_config_options(response: &Value) -> Vec<Value> {
    response
        .get("configOptions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn build_acp_model_descriptor(model: &Value, level_option: Option<&Value>) -> Value {
    let value = model.get("value").and_then(Value::as_str).unwrap_or("");
    let mut descriptor = json!({
        "slug": value,
        "name": model.get("name").and_then(Value::as_str).unwrap_or(value),
        "supportsFastMode": false,
        "supportsThinkingToggle": false,
    });
    if let Some(description) = model.get("description").cloned() {
        descriptor["description"] = description;
    }
    if let Some(level_option) = level_option {
        let efforts =
            flatten_acp_config_options(level_option.get("options").unwrap_or(&Value::Null));
        if !efforts.is_empty() {
            descriptor["supportedReasoningEfforts"] =
                json!(efforts
                .iter()
                .map(|effort| {
                    let value = effort.get("value").and_then(Value::as_str).unwrap_or("");
                    let mut item = json!({
                        "value": value,
                        "label": effort.get("name").and_then(Value::as_str).unwrap_or(value),
                    });
                    if let Some(description) = effort.get("description").cloned() {
                        item["description"] = description;
                    }
                    item
                })
                .collect::<Vec<_>>());
            if let Some(current) = level_option.get("currentValue").and_then(Value::as_str) {
                descriptor["defaultReasoningEffort"] = json!(current);
            }
        }
    }
    descriptor
}

/// Discover a provider's runtime model matrix through its ACP session config
/// options. This mirrors upstream: probe each model sequentially because the
/// reasoning ladder can change with the selected model, then restore the
/// original config before discarding the temporary process.
fn discover_acp_config_models_for_instance(
    provider: &str,
    cwd: &str,
    reasoning_config_id: &str,
    source: &str,
    instance_id: Option<&str>,
) -> Result<Value, WsErr> {
    let mut launch = acp_launch_profile_ex(provider, "full-access", None, None, &[])
        .ok_or_else(|| err(format!("{provider} does not support ACP discovery")))?;
    if provider == "acp" {
        apply_generic_acp_instance_launch(&mut launch, instance_id)?;
    }
    apply_provider_instance_binary_path(&mut launch, provider, instance_id);
    apply_devin_instance_launch(&mut launch, provider, instance_id, None)?;
    ensure_devin_cloud_cli_ready(provider, &launch, instance_id)?;
    let mut launch_wrapped = {
        let mut b = launch.process_binary.clone();
        let mut a = launch.args.clone();
        let _ = crate::devcontainer::apply_to_launch(cwd, &mut b, &mut a);
        (b, a)
    };
    let mut command = provider_process_command_for_provider_instance(
        provider,
        &launch_wrapped.0,
        instance_id,
        Some(std::path::Path::new(cwd)),
    )?;
    command
        .args(&launch_wrapped.1)
        .current_dir(if cwd.is_empty() { "." } else { cwd })
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (key, value) in &launch.env {
        command.env(key, value);
    }
    let mut child = command.spawn().map_err(|e| {
        err(format!(
            "could not launch `{}` for {provider} ACP discovery: {e}",
            launch.process_binary
        ))
    })?;
    let result = (|| -> Result<Value, WsErr> {
        let stdin = child.stdin.take().ok_or_else(|| err("acp stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| err("acp stdout"))?;
        let mut rpc = Rpc {
            stdin: Arc::new(Mutex::new(stdin)),
            reader: BufReader::new(stdout),
            next_id: 1,
            pending: Vec::new(),
            approval_ctx: None,
        };
        let initialize_result = rpc.call(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false},
                "clientInfo": {"name":"synara","version":"1.0.0"},
            }),
        )?;
        let auth_methods = initialize_result
            .get("authMethods")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let setup = |rpc: &mut Rpc| {
            rpc.call(
                "session/new",
                json!({"cwd": if cwd.is_empty() { "." } else { cwd }, "mcpServers": []}),
            )
        };
        // discovery is non-interactive: never trigger `authenticate` here — for
        // oauth providers like antigravity that makes the CLI open a browser
        // login window, and because discovery reruns on every provider refresh
        // it spammed the user with endless Google sign-in tabs. authentication
        // belongs to the user-initiated turn path only.
        let setup_result = match setup(&mut rpc) {
            Ok(result) => result,
            Err(e) => return Err(e),
        };
        let _ = &auth_methods;
        let session_id = setup_result
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                err(format!(
                    "{provider} ACP discovery session returned no sessionId"
                ))
            })?
            .to_string();
        let initial_options = acp_config_options(&setup_result);
        let discovery_model_config_id = if provider == "acp" {
            generic_acp_config_string(instance_id, "modelConfigId", "model")
        } else {
            "model".to_string()
        };
        let model_config = find_acp_select_config(&initial_options, &discovery_model_config_id, "model")
            .cloned()
            .ok_or_else(|| {
                err(format!(
                    "{provider} ACP did not advertise a model configuration option"
                ))
            })?;
        let original_model = model_config
            .get("currentValue")
            .and_then(Value::as_str)
            .map(str::to_string);
        let original_reasoning =
            find_acp_select_config(&initial_options, reasoning_config_id, "thought_level")
                .and_then(|option| option.get("currentValue").and_then(Value::as_str))
                .map(str::to_string);
        let model_options =
            flatten_acp_config_options(model_config.get("options").unwrap_or(&Value::Null));
        if model_options.is_empty() {
            return Err(err(format!("{provider} ACP model discovery returned no models")));
        }
        let mut models = Vec::new();
        for model in &model_options {
            let model_value = model.get("value").and_then(Value::as_str).unwrap_or("");
            let updated_options = match rpc.call(
                "session/set_config_option",
                json!({"sessionId": session_id, "configId": discovery_model_config_id, "value": model_value}),
            ) {
                Ok(response) => {
                    let options = acp_config_options(&response);
                    if options.is_empty() {
                        initial_options.clone()
                    } else {
                        options
                    }
                }
                Err(_) => initial_options.clone(),
            };
            let reasoning =
                find_acp_select_config(&updated_options, reasoning_config_id, "thought_level");
            models.push(build_acp_model_descriptor(model, reasoning));
        }
        if let Some(original_model) = original_model {
            let _ = rpc.call(
                "session/set_config_option",
                json!({"sessionId": session_id, "configId": "model", "value": original_model}),
            );
            if let Some(original_reasoning) = original_reasoning {
                let _ = rpc.call(
                    "session/set_config_option",
                    json!({"sessionId": session_id, "configId": reasoning_config_id, "value": original_reasoning}),
                );
            }
        }
        Ok(json!({"models": models, "source": source, "cached": false}))
    })();
    let _ = child.kill();
    let _ = child.wait();
    result
}

fn spawn_devin_cloud_acp() -> Result<(Child, Rpc), WsErr> {
    let mut child = spawn_session_reader("devinCloud", None, None)?;
    match initialize_session_reader(&mut child, false) {
        Ok(rpc) => Ok((child, rpc)),
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(error)
        }
    }
}

fn spawn_session_reader(
    provider: &str,
    instance_id: Option<&str>,
    cwd: Option<&std::path::Path>,
) -> Result<Child, WsErr> {
    let mode = if matches!(provider, "cursor" | "droid") { "approval-required" } else { "full-access" };
    let mut launch = acp_launch_profile(provider, mode, None)
        .ok_or_else(|| err(format!("{provider} does not support ACP stdio")))?;
    apply_provider_instance_binary_path(&mut launch, provider, instance_id);
    ensure_devin_cloud_cli_ready(provider, &launch, instance_id)?;
    let mut command = provider_process_command_for_provider_instance(
        provider,
        &launch.process_binary,
        instance_id,
        cwd,
    )?;
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    command.envs(launch.env.iter().copied());
    command
        .args(&launch.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command.spawn().map_err(|e| {
        err(format!(
            "could not launch `{}` for {provider} ACP: {e}",
            launch.process_binary
        ))
    })
}

fn initialize_session_reader(child: &mut Child, isolated: bool) -> Result<Rpc, WsErr> {
    let child_stdin = child.stdin.take().ok_or_else(|| err("acp stdin"))?;
    let stdout = child.stdout.take().ok_or_else(|| err("acp stdout"))?;
    let stdin = Arc::new(Mutex::new(child_stdin));
    let mut rpc = Rpc {
        stdin,
        reader: BufReader::new(stdout),
        next_id: 1,
        pending: Vec::new(),
        approval_ctx: None,
    };
    let params = json!({
        "protocolVersion": 1,
        "clientCapabilities": {"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false},
        "clientInfo": {"name":"synara","version":"1.0.0"},
    });
    if isolated {
        text_generation::call(&mut rpc, "initialize", params)?;
    } else {
        rpc.call("initialize", params)?;
    }
    Ok(rpc)
}

pub(crate) fn validate_cursor_import(cwd: &str, session_id: &str, instance_id: &str) -> Result<(), WsErr> {
    let dir = std::path::Path::new(cwd);
    if !dir.is_absolute() || !dir.is_dir() {
        return Err(err("Choose an existing workspace for Cursor."));
    }
    let child = spawn_session_reader("cursor", Some(instance_id), Some(dir))?;
    let params = json!({"sessionId":session_id,"cwd":cwd,"mcpServers":[]});
    with_session_reader(child, std::time::Duration::from_secs(20), None, move |mut rpc| {
        text_generation::call(&mut rpc, "session/load", params).map(|_| ())
    })
}

fn with_session_reader<T: Send + 'static>(
    mut child: Child,
    timeout: std::time::Duration,
    cancel: Option<crate::process_command::CliCancellationToken>,
    operation: impl FnOnce(Rpc) -> Result<T, WsErr> + Send + 'static,
) -> Result<T, WsErr> {
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    // Keep the child owned and unreaped until the supervisor has stopped
    // signalling its PID. A timeout must also interrupt the initialize call.
    let worker = std::thread::spawn(move || {
        let result = initialize_session_reader(&mut child, true).and_then(operation);
        let _ = tx.send(result);
        child
    });
    let deadline = std::time::Instant::now() + timeout;
    let result = loop {
        if cancel.as_ref().is_some_and(|token| token.load(Ordering::Acquire)) {
            break Err(err("ACP session cancelled."));
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break Err(err("ACP session timed out."));
        }
        match rx.recv_timeout(remaining.min(std::time::Duration::from_millis(50))) {
            Ok(result) => break result,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(_) => break Err(err("ACP session was interrupted.")),
        }
    };
    crate::process_command::terminate_process_tree_id(pid);
    let mut child = worker.join().map_err(|_| err("ACP worker stopped unexpectedly."))?;
    child.wait().map_err(|e| err(format!("Waiting for ACP: {e}")))?;
    result
}

mod text_generation;
pub(crate) use text_generation::generate_text;

/// List recent Devin Cloud sessions through the authenticated cloud ACP
/// transport. This is metadata-only and does not start cloud compute.
/// One-shot Devin Cloud review through the authenticated ACP transport:
/// model and reasoning are negotiated as first-class session config
/// (`devin_version` select, e.g. devin-swe21-high), never prompt hints.
/// Returns the agent's full response text for the single turn.
pub fn devin_cloud_oneshot(
    cwd: &str,
    prompt: &str,
    devin_version: Option<&str>,
) -> Result<String, WsErr> {
    let (mut child, mut rpc) = spawn_devin_cloud_acp()?;
    let result = (|| -> Result<String, WsErr> {
        let setup = rpc.call(
            "session/new",
            json!({"cwd": if cwd.is_empty() { "." } else { cwd }, "mcpServers": []}),
        )?;
        let session_id = setup
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| err("Devin Cloud review session returned no sessionId"))?
            .to_string();
        if let Some(version) = devin_version {
            rpc.call(
                "session/set_config_option",
                json!({"sessionId": session_id, "configId": "devin_version", "value": version}),
            )?;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut text = String::new();
        rpc.call_streaming(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": prompt}],
            }),
            &cancelled,
            |v| {
                if v.get("method").and_then(Value::as_str) != Some("session/update") {
                    return;
                }
                let update = v.pointer("/params/update").cloned().unwrap_or(Value::Null);
                if update.get("sessionUpdate").and_then(Value::as_str)
                    == Some("agent_message_chunk")
                {
                    if let Some(t) = update.pointer("/content/text").and_then(Value::as_str) {
                        text.push_str(t);
                    }
                }
            },
        )?;
        Ok(text)
    })();
    let _ = child.kill();
    let _ = child.wait();
    result
}

/// The `devin_version` model catalog exactly as the cloud ACP transport
/// advertises it (`session/new` configOptions), so the shell's review model
/// menu mirrors whatever Devin ships without a hardcoded list. Probed once
/// per process; an empty list means the CLI was unavailable or offline.
pub fn devin_cloud_model_catalog() -> Vec<(String, String)> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<Vec<(String, String)>>>> =
        std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Some(cached) = cache.lock().unwrap().as_ref() {
        return cached.clone();
    }
    let probe = (|| -> Result<Vec<(String, String)>, WsErr> {
        let (mut child, mut rpc) = spawn_devin_cloud_acp()?;
        let result = (|| -> Result<Vec<(String, String)>, WsErr> {
            let setup = rpc.call("session/new", json!({"cwd": ".", "mcpServers": []}))?;
            let mut out = Vec::new();
            for opt in setup
                .get("configOptions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                if opt.get("id").and_then(Value::as_str) != Some("devin_version") {
                    continue;
                }
                for entry in opt
                    .get("options")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                {
                    let value = entry.get("value").and_then(Value::as_str).unwrap_or("");
                    let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
                    if !value.is_empty() && !name.is_empty() {
                        out.push((value.to_string(), name.to_string()));
                    }
                }
            }
            Ok(out)
        })();
        let _ = child.kill();
        let _ = child.wait();
        result
    })();
    let catalog = probe.unwrap_or_default();
    // The probe consumed a throwaway cloud session; an empty catalog must not
    // be cached forever, or a transient offline start would hide every model.
    if !catalog.is_empty() {
        *cache.lock().unwrap() = Some(catalog.clone());
    }
    catalog
}

pub fn list_devin_cloud_sessions(limit: usize) -> Result<Vec<Value>, WsErr> {
    let (mut child, mut rpc) = spawn_devin_cloud_acp()?;
    let result = (|| {
        let response = rpc.call("session/list", json!({}))?;
        let mut sessions = response
            .get("sessions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        sessions.truncate(limit.max(1));
        Ok(sessions)
    })();
    let _ = child.kill();
    let _ = child.wait();
    result
}

fn cloud_chunk_text(update: &Value) -> String {
    update
        .get("content")
        .and_then(|content| {
            content
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    content.as_array().map(|parts| {
                        parts
                            .iter()
                            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
                            .filter_map(|part| part.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("")
                    })
                })
        })
        .unwrap_or_default()
}

/// Read the replayed text transcript of a cloud session. `session/load` emits
/// the replay as `session/update` notifications before its response; the ACP
/// client stores those in `pending` while waiting, so no cloud turn is started.
#[allow(clippy::type_complexity)]
pub fn read_devin_cloud_transcript(
    session_id: &str,
) -> Result<Vec<(String, String, Option<String>, String)>, WsErr> {
    let (mut child, mut rpc) = spawn_devin_cloud_acp()?;
    let result = (|| {
        rpc.call(
            "session/load",
            json!({"sessionId": session_id, "cwd": "/tmp", "mcpServers": []}),
        )?;
        let mut imported: Vec<(String, String, Option<String>, String)> = Vec::new();
        for (index, message) in std::mem::take(&mut rpc.pending).iter().enumerate() {
            if message.get("method").and_then(Value::as_str) != Some("session/update") {
                continue;
            }
            if message.pointer("/params/sessionId").and_then(Value::as_str) != Some(session_id) {
                continue;
            }
            let update = message
                .pointer("/params/update")
                .cloned()
                .unwrap_or(Value::Null);
            let role = match update.get("sessionUpdate").and_then(Value::as_str) {
                Some("user_message_chunk") => "user",
                Some("agent_message_chunk") => "assistant",
                _ => continue,
            };
            let text = cloud_chunk_text(&update);
            if text.trim().is_empty() {
                continue;
            }
            let meta = update.get("_meta").cloned().unwrap_or(Value::Null);
            let event_id = meta
                .get("cognition.ai/eventId")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| index.to_string());
            let timestamp = meta
                .get("cognition.ai/timestamp")
                .and_then(Value::as_str)
                .map(str::to_string);
            if let Some((last_role, last_text, _, last_id)) = imported.last_mut() {
                if last_role == role && *last_id == event_id {
                    last_text.push_str(&text);
                    continue;
                }
            }
            imported.push((role.to_string(), text, timestamp, event_id));
        }
        Ok(imported)
    })();
    let _ = child.kill();
    let _ = child.wait();
    result
}

/// Providers currently routed through the shared ACP stdio runtime. OpenCode is
/// deliberately absent: upstream drives it through its own HTTP/SSE server and
/// SDK rather than ACP stdio.
pub fn supports_provider(provider: &str) -> bool {
    matches!(
        provider,
        "devin" | "devinCloud" | "omp" | "cursor" | "grok" | "droid" | "antigravity" | "copilot" | "acp"
    )
}

fn ensure_devin_cloud_cli_ready(
    provider: &str,
    launch: &AcpLaunchProfile,
    instance_id: Option<&str>,
) -> Result<(), WsErr> {
    if provider != "devinCloud" {
        return Ok(());
    }
    let mut command = provider_process_command_for_provider_instance(
        provider,
        &launch.process_binary,
        instance_id,
        None,
    )?;
    match command
        .args(["auth", "status"])
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => {
            let detail = format!(
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
            .to_ascii_lowercase();
            if detail.contains("not logged in") || detail.contains("auth login") {
                Err(err(
                    "Devin Cloud uses the Devin CLI account. Run `devin auth login`, then retry.",
                ))
            } else {
                Err(err(
                    "Devin Cloud requires a Devin CLI version with `devin acp --cloud` support.",
                ))
            }
        }
        Err(e) => Err(err(format!(
            "could not launch `{}` for Devin Cloud CLI authentication check: {e}",
            launch.process_binary
        ))),
    }
}

/// Start an ACP provider before the first user prompt, authenticate/session-
/// configure it, and park the live process. This is the generic prewarm path
/// for Devin, OMP, Cursor, Grok, Droid and Antigravity.
pub fn prewarm_thread(provider: &str, thread_id: &str) -> Result<bool, WsErr> {
    if has_running_turn(thread_id) {
        return Ok(false);
    }
    if let Ok(parked_map) = PARKED.lock() {
        if parked_map.contains_key(thread_id) {
            return Ok(false);
        }
    }
    let conn = open_state_rw()?;
    let (raw_cwd, interaction_mode, model_json): (String, String, Option<String>) = conn
        .query_row(
            "SELECT COALESCE(NULLIF(t.working_directory, ''), NULLIF(t.worktree_path, ''), NULLIF(t.associated_worktree_path, ''), p.workspace_root, ''), \
                    t.interaction_mode, t.model_selection_json \
             FROM projection_threads t JOIN projection_projects p ON p.project_id=t.project_id \
             WHERE t.thread_id=?1",
            params![thread_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|e| err(format!("acp prewarm thread lookup: {e}")))?;
    let stored_session: Option<String> = conn
        .query_row(
            "SELECT provider_thread_id FROM projection_thread_sessions WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .ok()
        .flatten()
        .or_else(|| crate::provider_resume::imported_session_id(&conn, thread_id, provider));
    let turn_runtime_mode: String = conn
        .query_row(
            "SELECT runtime_mode FROM projection_thread_sessions WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| "full-access".to_string());
    let cwd = if !raw_cwd.is_empty() && std::path::Path::new(&raw_cwd).is_dir() {
        raw_cwd
    } else {
        std::env::var("HOME").unwrap_or_else(|_| "/".to_string())
    };
    let model_value = model_json
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or(Value::Null);
    let selected_model = selected_acp_model(provider, &model_value);
    let reasoning_effort = model_value
        .pointer("/options/reasoningEffort")
        .and_then(Value::as_str)
        .or_else(|| model_value.get("reasoningEffort").and_then(Value::as_str))
        .map(str::to_string);
    let omp_thinking_level = model_value
        .pointer("/options/thinkingLevel")
        .and_then(Value::as_str)
        .or_else(|| model_value.get("thinkingLevel").and_then(Value::as_str))
        .or(reasoning_effort.as_deref())
        .map(str::to_string);
    let additional_dirs: Vec<String> = conn
        .query_row(
            "SELECT p.additional_folders_json FROM projection_projects p \
             JOIN projection_threads t ON t.project_id = p.project_id WHERE t.thread_id = ?1",
            params![thread_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|entry| {
            entry.as_str().map(str::to_string).or_else(|| {
                entry
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
        })
        .collect();
    let mut launch = acp_launch_profile_ex(
        provider,
        &turn_runtime_mode,
        selected_model.as_deref(),
        reasoning_effort.as_deref(),
        &additional_dirs,
    )
    .ok_or_else(|| {
        err(format!(
            "Provider \"{provider}\" does not support ACP stdio"
        ))
    })?;
    let prewarm_instance_id = model_value.get("instanceId").and_then(Value::as_str);
    if provider == "acp" {
        apply_generic_acp_instance_launch(&mut launch, prewarm_instance_id)?;
    }
    apply_provider_instance_binary_path(&mut launch, provider, prewarm_instance_id);
    let launch_key = acp_launch_key(
        provider,
        model_value.get("instanceId").and_then(Value::as_str),
        selected_model.as_deref(),
        &turn_runtime_mode,
        &cwd,
    );
    ensure_devin_cloud_cli_ready(provider, &launch, prewarm_instance_id)?;
    let mut launch_wrapped = {
        let mut b = launch.process_binary.clone();
        let mut a = launch.args.clone();
        let _ = crate::devcontainer::apply_to_launch(&cwd, &mut b, &mut a);
        (b, a)
    };
    let mut command = provider_process_command_for_provider_instance(
        provider,
        &launch_wrapped.0,
        model_value.get("instanceId").and_then(Value::as_str),
        Some(std::path::Path::new(&cwd)),
    )?;
    command
        .args(&launch_wrapped.1)
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (key, value) in &launch.env {
        command.env(key, value);
    }
    let mut child = command.spawn().map_err(|e| {
        err(format!(
            "could not launch `{}` for {} ACP: {e}",
            launch.process_binary, launch.display_name
        ))
    })?;
    let child_stdin = child.stdin.take().ok_or_else(|| err("acp stdin"))?;
    let stdout = child.stdout.take().ok_or_else(|| err("acp stdout"))?;
    let stdin = Arc::new(Mutex::new(child_stdin));
    let mut rpc = Rpc {
        stdin,
        reader: BufReader::new(stdout),
        next_id: 1,
        pending: Vec::new(),
        approval_ctx: None,
    };
    let prepared = (|| -> Result<String, WsErr> {
        let initialize_result = rpc.call(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false},
                "clientInfo": {"name":"synara","version":"1.0.0"},
            }),
        )?;
        let auth_methods = initialize_result
            .get("authMethods")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mcp_servers = if provider != "devinCloud"
            && initialize_result
                .pointer("/agentCapabilities/mcpCapabilities/http")
                .and_then(Value::as_bool)
                == Some(true)
        {
            json!([{"type":"http","name":"synara","url":crate::agent_gateway_mcp::agent_gateway_url(),"headers":[{"name":"Authorization","value":format!("Bearer {}",crate::agent_gateway_mcp::issue_thread_token(&thread_id))}]}])
        } else {
            json!([])
        };
        let try_setup = |rpc: &mut Rpc| -> Result<(String, Value), WsErr> {
            if let Some(sid) = stored_session.as_deref() {
                match rpc.call(
                    "session/load",
                    json!({"sessionId":sid,"cwd":cwd,"mcpServers":mcp_servers}),
                ) {
                    Ok(res) => {
                        return Ok((
                            sid.to_string(),
                            res.get("modes").cloned().unwrap_or(Value::Null),
                        ));
                    }
                    Err(e) if is_auth_required_error(&e) => return Err(e),
                    Err(_) => {}
                }
            }
            let res = rpc.call("session/new", json!({"cwd":cwd,"mcpServers":mcp_servers}))?;
            let id = res
                .get("sessionId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("session/new returned no sessionId"))?
                .to_string();
            Ok((id, res.get("modes").cloned().unwrap_or(Value::Null)))
        };
        let (session_id, mode_state) = match try_setup(&mut rpc) {
            Ok(ok) => ok,
            Err(e) if is_auth_required_error(&e) && !auth_methods.is_empty() => {
                let Some(method) = select_auth_method(provider, &auth_methods) else {
                    return Err(e);
                };
                rpc.call("authenticate", json!({"methodId":method}))?;
                try_setup(&mut rpc)?
            }
            Err(e) => return Err(e),
        };
        if let Ok(Some(mode_id)) = resolve_acp_mode(
            provider,
            &mode_state,
            &turn_runtime_mode,
            &interaction_mode,
            crate::server_settings::current()
                .get("autoEngine")
                .and_then(Value::as_str)
                .unwrap_or("native"),
        ) {
            let _ = rpc.call(
                "session/set_mode",
                json!({"sessionId":session_id,"modeId":mode_id}),
            );
        }
        if provider == "devin" {
            apply_devin_model_config_options(
                &mut rpc,
                &session_id,
                &model_value,
                selected_model.as_deref(),
            )?;
        }
        if provider == "omp" {
            apply_omp_session_configuration(
                &mut rpc,
                &session_id,
                selected_model.as_deref(),
                omp_thinking_level.as_deref(),
            )?;
            apply_omp_interaction_mode(&mut rpc, &session_id, &interaction_mode);
        }
        if provider == "droid" {
            apply_droid_session_configuration(
                &mut rpc,
                &session_id,
                selected_model.as_deref(),
                reasoning_effort.as_deref(),
            )?;
            apply_droid_interaction_mode(
                &mut rpc,
                &session_id,
                &interaction_mode,
                &turn_runtime_mode,
            );
        }
        if provider == "cursor" {
            apply_cursor_session_configuration(&mut rpc, &session_id, &model_value);
        }
        if provider == "antigravity" {
            apply_antigravity_session_configuration(
                &mut rpc,
                &session_id,
                selected_model.as_deref(),
                reasoning_effort.as_deref(),
            )?;
        }
        if provider == "acp" {
            apply_generic_acp_session_configuration(
                &mut rpc,
                &session_id,
                model_value.get("instanceId").and_then(Value::as_str),
                selected_model.as_deref(),
                reasoning_effort.as_deref(),
            )?;
        }
        Ok(session_id)
    })();
    match prepared {
        Ok(session_id) => {
            let lifecycle_generation =
                if crate::orchestration_engine::current_provider_lifecycle_generation(
                    &conn, thread_id,
                )
                .is_some()
                {
                    match crate::orchestration_engine::provider_session_started(
                        &conn,
                        thread_id,
                        provider,
                        &turn_runtime_mode,
                        &iso_now_ms(),
                    ) {
                        Ok(generation) => Some(generation),
                        Err(error) => {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Err(error);
                        }
                    }
                } else {
                    None
                };

            let parked = ParkedSession {
                child,
                rpc,
                session_id,
                launch_key,
                lifecycle_generation,
                active_model: selected_model.clone(),
                active_effort: reasoning_effort.clone(),
                history: Arc::new(Mutex::new(Vec::new())),
            };
            let registered = if let Ok(mut parked_map) = PARKED.lock() {
                parked_map.insert(thread_id.to_string(), parked);
                true
            } else {
                drop_parked(parked);
                false
            };
            if registered {
                crate::parked_lru::register(thread_id, "acp");
            }
            Ok(true)
        }
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(e)
        }
    }
}

fn apply_omp_session_configuration(
    rpc: &mut Rpc,
    session_id: &str,
    model: Option<&str>,
    thinking_level: Option<&str>,
) -> Result<(), WsErr> {
    if let Some(model) = model.map(str::trim).filter(|value| !value.is_empty()) {
        rpc.call(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "model", "value": model}),
        )?;
    }
    if let Some(thinking) = thinking_level
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        rpc.call(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "thinking", "value": thinking.to_ascii_lowercase()}),
        )?;
    }
    Ok(())
}

fn apply_droid_session_configuration(
    rpc: &mut Rpc,
    session_id: &str,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
) -> Result<(), WsErr> {
    if let Some(model) = model.map(str::trim).filter(|value| !value.is_empty()) {
        rpc.call(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "model", "value": model}),
        )?;
    }
    if let Some(effort) = reasoning_effort
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        rpc.call(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "reasoning_effort", "value": effort}),
        )?;
    }
    Ok(())
}

fn apply_droid_interaction_mode(
    rpc: &mut Rpc,
    session_id: &str,
    interaction_mode: &str,
    runtime_mode: &str,
) {
    let mode = if interaction_mode == "plan" {
        "spec"
    } else if runtime_mode == "full-access" {
        "auto-high"
    } else {
        "normal"
    };
    if rpc
        .call(
            "session/set_mode",
            json!({"sessionId": session_id, "modeId": mode}),
        )
        .is_err()
    {
        let _ = rpc.call(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "autonomy_level", "value": mode}),
        );
    }
}

fn apply_cursor_session_configuration(rpc: &mut Rpc, session_id: &str, model_selection: &Value) {
    for params in cursor_session_configuration(session_id, model_selection) {
        let _ = rpc.call("session/set_config_option", params);
    }
}

fn cursor_session_configuration(session_id: &str, model_selection: &Value) -> Vec<Value> {
    let mut updates = Vec::new();
    let Some(raw_model) = model_selection
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Vec::new();
    };
    let base_model = raw_model.split('[').next().unwrap_or(raw_model).trim();
    let acp_model = if base_model.is_empty() || base_model == "auto" {
        "default"
    } else {
        base_model
    };
    updates.push(json!({"sessionId": session_id, "configId": "model", "value": acp_model}));
    if let Some(effort) = model_selection
        .pointer("/options/reasoningEffort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let key = if base_model.contains("claude") || base_model.contains("grok") {
            "effort"
        } else {
            "reasoning"
        };
        let value = if effort == "xhigh" {
            "extra-high"
        } else {
            effort
        };
        updates.push(json!({"sessionId": session_id, "configId": key, "value": value}));
    }
    for (option_key, config_id) in [("thinking", "thinking"), ("fastMode", "fast")] {
        if let Some(value) = model_selection
            .pointer(&format!("/options/{option_key}"))
            .and_then(Value::as_bool)
        {
            updates.push(json!({"sessionId": session_id, "configId": config_id, "type": "boolean", "value": value}));
        }
    }
    if let Some(context) = model_selection
        .pointer("/options/contextWindow")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        updates.push(json!({"sessionId": session_id, "configId": "context", "value": context}));
    }
    updates
}

fn apply_antigravity_session_configuration(
    rpc: &mut Rpc,
    session_id: &str,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
) -> Result<(), WsErr> {
    if let Some(model) = model.map(str::trim).filter(|value| !value.is_empty()) {
        rpc.call(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "model", "value": model}),
        )?;
    }
    if let Some(effort) = reasoning_effort
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        rpc.call(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "thought_level", "value": effort}),
        )?;
    }
    Ok(())
}

fn apply_omp_interaction_mode(rpc: &mut Rpc, session_id: &str, interaction_mode: &str) {
    let mode = if interaction_mode == "plan" {
        "plan"
    } else {
        "default"
    };
    let _ = rpc.call(
        "session/set_config_option",
        json!({"sessionId": session_id, "configId": "mode", "value": mode}),
    );
}

fn normalize_cursor_reasoning(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "max" => Some("max"),
        "xhigh" | "extra-high" | "extra high" => Some("xhigh"),
        _ => None,
    }
}

fn cursor_reasoning_label(value: &str) -> String {
    match value {
        "xhigh" => "Extra High".to_string(),
        "max" => "Max".to_string(),
        other => {
            let mut chars = other.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                .unwrap_or_default()
        }
    }
}

fn humanize_cursor_model(value: &str) -> String {
    value
        .split(|ch| ch == '-' || ch == '_' || ch == '/')
        .filter(|part| !part.is_empty())
        .map(|part| match part.to_ascii_lowercase().as_str() {
            "gpt" => "GPT".to_string(),
            "ai" => "AI".to_string(),
            "codex" => "Codex".to_string(),
            "claude" => "Claude".to_string(),
            "opus" => "Opus".to_string(),
            "sonnet" => "Sonnet".to_string(),
            "haiku" => "Haiku".to_string(),
            "gemini" => "Gemini".to_string(),
            "grok" => "Grok".to_string(),
            other => {
                let mut chars = other.chars();
                chars
                    .next()
                    .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                    .unwrap_or_default()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn infer_cursor_upstream_provider(slug: &str, name: &str) -> (&'static str, &'static str) {
    let token = format!("{slug} {name}").to_ascii_lowercase();
    if token.contains("claude") {
        ("anthropic", "Anthropic")
    } else if token.contains("gemini") {
        ("google", "Google")
    } else if token.contains("grok") {
        ("xai", "xAI")
    } else if token.contains("kimi") {
        ("moonshot", "Moonshot AI")
    } else if token.contains("deepseek") {
        ("deepseek", "DeepSeek")
    } else if token.contains("qwen") {
        ("alibaba", "Alibaba")
    } else if token.contains("llama") {
        ("meta", "Meta")
    } else if token.contains("mistral") {
        ("mistral", "Mistral")
    } else if token.contains("nemotron") {
        ("nvidia", "NVIDIA")
    } else if token.contains("gpt")
        || token.contains("codex")
        || token.contains("o1")
        || token.contains("o3")
        || token.contains("o4")
    {
        ("openai", "OpenAI")
    } else {
        ("cursor", "Cursor")
    }
}

fn cursor_is_effort_config(option: &Value) -> bool {
    let id = option
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let name = option
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    id == "effort"
        || id == "reasoning"
        || name == "effort"
        || name == "reasoning"
        || name.contains("effort")
        || name.contains("reasoning")
        || option.get("category").and_then(Value::as_str) == Some("thought_level")
}

fn cursor_is_context_config(option: &Value) -> bool {
    let id = option
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let name = option
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    option.get("category").and_then(Value::as_str) == Some("model_config")
        && (id == "context" || id == "context_size" || name.contains("context"))
}

fn build_cursor_acp_model_descriptor(model: &Value) -> Option<Value> {
    let raw_slug = model.get("value").and_then(Value::as_str)?.trim();
    if raw_slug.is_empty() {
        return None;
    }
    let slug = if raw_slug == "default" {
        "auto"
    } else {
        raw_slug
    };
    let config_options = model
        .get("configOptions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let name = model
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| humanize_cursor_model(slug));
    let (provider_id, provider_name) = infer_cursor_upstream_provider(slug, &name);
    let mut descriptor = json!({
        "slug": slug,
        "name": name,
        "upstreamProviderId": provider_id,
        "upstreamProviderName": provider_name,
    });
    if let Some(effort_option) = config_options
        .iter()
        .find(|option| cursor_is_effort_config(option))
    {
        let efforts =
            flatten_acp_config_options(effort_option.get("options").unwrap_or(&Value::Null))
                .iter()
                .filter_map(|entry| {
                    let raw = entry.get("value").and_then(Value::as_str)?;
                    let value = normalize_cursor_reasoning(raw)?;
                    Some(json!({"value": value, "label": cursor_reasoning_label(value)}))
                })
                .collect::<Vec<_>>();
        if !efforts.is_empty() {
            descriptor["supportedReasoningEfforts"] = json!(efforts);
            if let Some(current) = effort_option
                .get("currentValue")
                .and_then(Value::as_str)
                .and_then(normalize_cursor_reasoning)
            {
                descriptor["defaultReasoningEffort"] = json!(current);
            }
        }
    }
    if let Some(context_option) = config_options
        .iter()
        .find(|option| cursor_is_context_config(option))
    {
        let current = context_option.get("currentValue").and_then(Value::as_str);
        let contexts = flatten_acp_config_options(
            context_option.get("options").unwrap_or(&Value::Null),
        )
        .iter()
        .filter_map(|entry| {
            let value = entry.get("value").and_then(Value::as_str)?;
            let label = if value.eq_ignore_ascii_case("1m") {
                "1M".to_string()
            } else {
                value.to_ascii_uppercase()
            };
            Some(json!({"value": value, "label": label, "isDefault": Some(value) == current}))
        })
        .collect::<Vec<_>>();
        if !contexts.is_empty() {
            if let Some(current) = current {
                descriptor["defaultContextWindow"] = json!(current);
            }
            descriptor["contextWindowOptions"] = json!(contexts);
        }
    }
    if config_options.iter().any(|option| {
        option
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| id.eq_ignore_ascii_case("thinking"))
    }) {
        descriptor["supportsThinkingToggle"] = json!(true);
    }
    if config_options.iter().any(|option| {
        option
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| id.eq_ignore_ascii_case("fast"))
    }) {
        descriptor["supportsFastMode"] = json!(true);
    }
    Some(descriptor)
}

/// Discover Cursor's parameterized model matrix through its ACP extension.
pub(crate) fn discover_cursor_models(
    cwd: &str,
    instance_id: Option<&str>,
) -> Result<Value, WsErr> {
    let mut launch = acp_launch_profile_ex("cursor", "full-access", None, None, &[])
        .ok_or_else(|| err("Cursor does not support ACP discovery"))?;
    apply_provider_instance_binary_path(&mut launch, "cursor", instance_id);
    let mut launch_wrapped = {
        let mut b = launch.process_binary.clone();
        let mut a = launch.args.clone();
        let _ = crate::devcontainer::apply_to_launch(cwd, &mut b, &mut a);
        (b, a)
    };
    let mut command = provider_process_command_for_provider_instance(
        "cursor",
        &launch_wrapped.0,
        instance_id,
        Some(std::path::Path::new(cwd)),
    )?;
    command
        .args(&launch_wrapped.1)
        .current_dir(if cwd.is_empty() { "." } else { cwd })
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (key, value) in &launch.env {
        command.env(key, value);
    }
    let mut child = command.spawn().map_err(|e| {
        err(format!(
            "could not launch `{}` for Cursor ACP discovery: {e}",
            launch.process_binary
        ))
    })?;
    let result = (|| -> Result<Value, WsErr> {
        let stdin = child.stdin.take().ok_or_else(|| err("acp stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| err("acp stdout"))?;
        let mut rpc = Rpc {
            stdin: Arc::new(Mutex::new(stdin)),
            reader: BufReader::new(stdout),
            next_id: 1,
            pending: Vec::new(),
            approval_ctx: None,
        };
        let initialize_result = rpc.call(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {"_meta":{"parameterizedModelPicker":true}},
                "clientInfo": {"name":"synara","version":"1.0.0"},
            }),
        )?;
        let auth_methods = initialize_result
            .get("authMethods")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let setup = |rpc: &mut Rpc| {
            rpc.call(
                "session/new",
                json!({"cwd": if cwd.is_empty() { "." } else { cwd }, "mcpServers": []}),
            )
        };
        // non-interactive discovery must not authenticate (see antigravity note)
        let setup_result = match setup(&mut rpc) {
            Ok(result) => result,
            Err(e) => return Err(e),
        };
        let _ = &auth_methods;
        let session_id = setup_result
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| err("Cursor ACP discovery session returned no sessionId"))?;
        let response = rpc.call(
            "cursor/list_available_models",
            json!({"sessionId": session_id}),
        )?;
        let mut seen = std::collections::HashSet::new();
        let models = response
            .get("models")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(build_cursor_acp_model_descriptor)
            .filter(|model| {
                let slug = model.get("slug").and_then(Value::as_str).unwrap_or("");
                !slug.is_empty() && seen.insert(slug.to_string())
            })
            .collect::<Vec<_>>();
        if models.is_empty() {
            return Err(err("Cursor ACP model discovery returned no models"));
        }
        Ok(json!({"models": models, "source": "cursor.acp", "cached": false}))
    })();
    let _ = child.kill();
    let _ = child.wait();
    result
}

/// Copilot model discovery: the ACP server requires authentication before
/// session/new, and there is no unauthenticated model-listing command. Until
/// the user runs `copilot login`, degrade to the documented static catalog so
/// the picker stays usable and the error at turn time is explicit.
pub(crate) fn discover_copilot_models(cwd: &str) -> Result<Value, WsErr> {
    let launch = acp_launch_profile_ex("copilot", "full-access", None, None, &[])
        .ok_or_else(|| err("Copilot does not support ACP discovery"))?;
    let binary_missing = provider_process_command_for_provider_instance(
        "copilot",
        &launch.process_binary,
        None,
        Some(std::path::Path::new(cwd)),
    )?
    .arg("--version")
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .status()
    .map(|s| !s.success())
    .unwrap_or(true);
    if binary_missing {
        return Err(err("Copilot CLI is not installed"));
    }
    // Static catalog: the models Copilot CLI documents, led by `auto` which
    // delegates the choice to the Copilot service. When authenticated ACP
    // discovery becomes available this list is replaced by the live one.
    Ok(json!({
        "models": [
            {"slug": "auto", "name": "Auto (Copilot picks)"},
            {"slug": "gpt-6.2-sol", "name": "GPT-6.2 Sol"},
            {"slug": "gpt-5.6-sol", "name": "GPT-5.6 Sol"},
            {"slug": "claude-sonnet-5.5", "name": "Claude Sonnet 5.5"},
            {"slug": "claude-opus-5.5", "name": "Claude Opus 5.5"},
            {"slug": "gemini-3.8-flash", "name": "Gemini 3.8 Flash"}
        ],
        "source": "copilot.static",
        "cached": false,
        "degraded": true,
        "degradedReason": "Run `copilot login` to unlock the live model catalog"
    }))
}

/// Upstream adapter listCommands poll (OMP/Devin/Droid): re-read available
/// commands every 25ms for up to 500ms when the initial advertise is empty.
const ACP_COMMAND_DISCOVERY_POLL_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(500);
const ACP_COMMAND_DISCOVERY_POLL_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(25);

/// Upstream `OmpAdapter.listCommands` bounds the whole command discovery effect
/// with `OMP_MODEL_DISCOVERY_TIMEOUT_MS` (30s), including ACP startup and the
/// available-commands poll, and maps the timeout to this exact detail string.
const OMP_ACP_COMMAND_DISCOVERY_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(30_000);
const OMP_ACP_COMMAND_DISCOVERY_TIMEOUT_MESSAGE: &str =
    "Timed out while discovering Omp commands over ACP.";

fn acp_command_discovery_timeout(provider: &str) -> Option<std::time::Duration> {
    (provider == "omp").then_some(OMP_ACP_COMMAND_DISCOVERY_TIMEOUT)
}

fn normalize_available_commands(commands: &[Value]) -> Vec<Value> {
    commands
        .iter()
        .filter_map(|command| {
            let name = command.get("name").and_then(Value::as_str)?.trim();
            if name.is_empty() {
                return None;
            }
            let mut out = json!({"name": name});
            if let Some(description) = command.get("description").and_then(Value::as_str) {
                if !description.trim().is_empty() {
                    out["description"] = json!(description);
                }
            }
            Some(out)
        })
        .collect()
}

fn available_commands_from_setup_result(setup_result: &Value) -> Vec<Value> {
    setup_result
        .get("availableCommands")
        .and_then(Value::as_array)
        .map(|commands| normalize_available_commands(commands))
        .unwrap_or_default()
}

/// Extract the advertised commands from an ACP `available_commands_update`
/// notification. Returns `None` for any other protocol message so callers can
/// scan a mixed notification stream.
fn available_commands_from_update_notification(message: &Value) -> Option<Vec<Value>> {
    if message.get("method").and_then(Value::as_str) != Some("session/update") {
        return None;
    }
    let update = message.get("params")?.get("update")?;
    if update.get("sessionUpdate").and_then(Value::as_str) != Some("available_commands_update") {
        return None;
    }
    let commands = update.get("availableCommands")?.as_array()?;
    Some(normalize_available_commands(commands))
}

/// The narrowest protocol-level support needed to observe late command
/// advertisements: `session/update` notifications arrive after `session/new`
/// resolves, so a reader thread feeds parsed command updates to the polling
/// loop until commands appear or the 500ms budget expires. Upstream reads a
/// local runtime ref; this approximates the same ref updates from stdout.
fn poll_available_commands_from_reader(
    reader: BufReader<std::process::ChildStdout>,
    timeout: std::time::Duration,
    poll_interval: std::time::Duration,
) -> Vec<Value> {
    let (tx, rx) = std::sync::mpsc::channel::<Vec<Value>>();
    std::thread::spawn(move || {
        let mut reader = reader;
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
                        continue;
                    };
                    if let Some(commands) = available_commands_from_update_notification(&message) {
                        if tx.send(commands).is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });
    await_available_commands(Vec::new(), Some(&rx), timeout, poll_interval)
}

/// Factored polling loop shared with tests. Initially advertised commands win
/// immediately; otherwise wait for non-empty command updates at the poll
/// cadence until the timeout elapses. Empty updates never end the wait.
fn await_available_commands(
    initial: Vec<Value>,
    incoming: Option<&std::sync::mpsc::Receiver<Vec<Value>>>,
    timeout: std::time::Duration,
    poll_interval: std::time::Duration,
) -> Vec<Value> {
    if !initial.is_empty() {
        return initial;
    }
    let Some(incoming) = incoming else {
        return initial;
    };
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Vec::new();
        }
        let wait = if poll_interval.is_zero() {
            remaining
        } else {
            poll_interval.min(remaining)
        };
        match incoming.recv_timeout(wait) {
            Ok(commands) if !commands.is_empty() => return commands,
            Ok(_) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Vec::new(),
        }
    }
}

/// Discover provider-native slash commands advertised by an ACP session.
pub(crate) fn discover_acp_commands(
    provider: &str,
    cwd: &str,
    instance_id: Option<&str>,
) -> Result<Vec<Value>, WsErr> {
    discover_acp_commands_with_overrides(provider, cwd, None, instance_id, None, &[])
}

/// Discovery variant that lets a caller pin the already-resolved provider
/// binary and append account overrides (for example OMP's
/// `PI_CODING_AGENT_DIR`) without changing the generic ACP launch path.
/// `session_cwd` is the protocol cwd (a WSL UNC workspace becomes its Linux
/// path) while the child process keeps launching in `cwd`.
pub(crate) fn discover_acp_commands_with_overrides(
    provider: &str,
    cwd: &str,
    session_cwd: Option<&str>,
    instance_id: Option<&str>,
    binary_override: Option<&str>,
    extra_environment: &[(String, String)],
) -> Result<Vec<Value>, WsErr> {
    discover_acp_commands_with_overrides_and_timeout(
        provider,
        cwd,
        session_cwd,
        instance_id,
        binary_override,
        extra_environment,
        acp_command_discovery_timeout(provider),
    )
}

fn discover_acp_commands_with_overrides_and_timeout(
    provider: &str,
    cwd: &str,
    session_cwd: Option<&str>,
    instance_id: Option<&str>,
    binary_override: Option<&str>,
    extra_environment: &[(String, String)],
    timeout: Option<std::time::Duration>,
) -> Result<Vec<Value>, WsErr> {
    let deadline = timeout.map(|timeout| std::time::Instant::now() + timeout);
    let session_cwd = session_cwd
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(cwd);
    let mut launch = acp_launch_profile_ex(provider, "full-access", None, None, &[])
        .ok_or_else(|| err(format!("{provider} does not support ACP command discovery")))?;
    match binary_override.map(str::trim).filter(|value| !value.is_empty()) {
        Some(binary) => {
            launch.process_binary = binary.to_string();
            launch.binary = binary.to_string();
        }
        None => apply_provider_instance_binary_path(&mut launch, provider, instance_id),
    }
    let mut launch_wrapped = {
        let mut b = launch.process_binary.clone();
        let mut a = launch.args.clone();
        let _ = crate::devcontainer::apply_to_launch(cwd, &mut b, &mut a);
        (b, a)
    };
    let mut command = provider_process_command_for_provider_instance(
        provider,
        &launch_wrapped.0,
        instance_id,
        Some(std::path::Path::new(cwd)),
    )?;
    command
        .args(&launch_wrapped.1)
        .current_dir(if cwd.is_empty() { "." } else { cwd })
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (key, value) in &launch.env {
        command.env(key, value);
    }
    for (key, value) in extra_environment {
        command.env(key, value);
    }
    let mut child = command.spawn().map_err(|e| {
        err(format!(
            "could not launch `{}` for {provider} command discovery: {e}",
            launch.process_binary
        ))
    })?;
    let result = (|| -> Result<Vec<Value>, WsErr> {
        let stdin = child.stdin.take().ok_or_else(|| err("acp stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| err("acp stdout"))?;
        let rpc = Rpc {
            stdin: Arc::new(Mutex::new(stdin)),
            reader: BufReader::new(stdout),
            next_id: 1,
            pending: Vec::new(),
            approval_ctx: None,
        };
        let Some(deadline) = deadline else {
            return discover_acp_commands_over_rpc(rpc, provider, session_cwd);
        };
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            crate::process_command::terminate_process_tree_id(child.id());
            let _ = child.kill();
            return Err(err(OMP_ACP_COMMAND_DISCOVERY_TIMEOUT_MESSAGE));
        }
        let provider_owned = provider.to_string();
        let session_cwd_owned = session_cwd.to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = discover_acp_commands_over_rpc(
                rpc,
                &provider_owned,
                &session_cwd_owned,
            );
            let _ = tx.send(result);
        });
        match rx.recv_timeout(remaining) {
            Ok(result) => {
                let _ = worker.join();
                result
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                crate::process_command::terminate_process_tree_id(child.id());
                let _ = child.kill();
                let _ = worker.join();
                Err(err(OMP_ACP_COMMAND_DISCOVERY_TIMEOUT_MESSAGE))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let _ = worker.join();
                Err(err(format!(
                    "could not complete ACP command discovery for {provider}"
                )))
            }
        }
    })();
    let _ = child.kill();
    let _ = child.wait();
    result
}

fn discover_acp_commands_over_rpc(
    mut rpc: Rpc,
    provider: &str,
    session_cwd: &str,
) -> Result<Vec<Value>, WsErr> {
    let initialize_result = rpc.call(
        "initialize",
        json!({
            "protocolVersion": 1,
            "clientCapabilities": {"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false},
            "clientInfo": {"name":"synara","version":"1.0.0"},
        }),
    )?;
    let auth_methods = initialize_result
        .get("authMethods")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let setup = |rpc: &mut Rpc| {
        rpc.call(
            "session/new",
            json!({"cwd": if session_cwd.is_empty() { "." } else { session_cwd }, "mcpServers": []}),
        )
    };
    // non-interactive discovery must not authenticate (see antigravity note)
    let setup_result = match setup(&mut rpc) {
        Ok(result) => result,
        Err(e) => return Err(e),
    };
    let _ = &auth_methods;
    let mut commands = available_commands_from_setup_result(&setup_result);
    if commands.is_empty() {
        // Notifications received while waiting for the session/new response
        // are queued in `pending`; the last available_commands_update wins,
        // matching upstream's shared availableCommands ref.
        for message in std::mem::take(&mut rpc.pending) {
            if let Some(updated) = available_commands_from_update_notification(&message) {
                commands = updated;
            }
        }
    }
    if commands.is_empty() && matches!(provider, "omp" | "devin" | "droid") {
        let Rpc {
            stdin: _stdin,
            reader,
            ..
        } = rpc;
        commands = poll_available_commands_from_reader(
            reader,
            ACP_COMMAND_DISCOVERY_POLL_TIMEOUT,
            ACP_COMMAND_DISCOVERY_POLL_INTERVAL,
        );
    }
    Ok(commands)
}

pub(crate) fn discover_generic_acp_models(cwd: &str, instance_id: Option<&str>) -> Result<Value, WsErr> {
    if let Some(config) = generic_acp_instance_config(instance_id) {
        let static_models = config
            .get("models")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|model| {
                let slug = model
                    .get("slug")
                    .and_then(Value::as_str)
                    .or_else(|| model.get("value").and_then(Value::as_str))?
                    .trim();
                if slug.is_empty() {
                    return None;
                }
                let name = model
                    .get("name")
                    .and_then(Value::as_str)
                    .or_else(|| model.get("label").and_then(Value::as_str))
                    .unwrap_or(slug);
                let mut descriptor = json!({"slug": slug, "name": name});
                let efforts = model
                    .get("reasoningEfforts")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|value| json!({"value": value, "label": value}))
                    .collect::<Vec<_>>();
                if !efforts.is_empty() {
                    descriptor["supportedReasoningEfforts"] = json!(efforts);
                }
                Some(descriptor)
            })
            .collect::<Vec<_>>();
        if !static_models.is_empty() {
            return Ok(json!({"models": static_models, "source": "acp.static", "cached": false}));
        }
    }
    let effort_id = generic_acp_config_string(instance_id, "effortConfigId", "thinking");
    discover_acp_config_models_for_instance("acp", cwd, &effort_id, "acp.live", instance_id)
}

pub(crate) fn discover_droid_models(
    cwd: &str,
    instance_id: Option<&str>,
) -> Result<Value, WsErr> {
    discover_acp_config_models_for_instance(
        "droid",
        cwd,
        "reasoning_effort",
        "droid-acp",
        instance_id,
    )
}

pub(crate) fn discover_antigravity_models(
    cwd: &str,
    instance_id: Option<&str>,
) -> Result<Value, WsErr> {
    discover_acp_config_models_for_instance(
        "antigravity",
        cwd,
        "thought_level",
        "antigravity.acp",
        instance_id,
    )
}

/// Compact a warm ACP session by sending the provider-native `/compact`
/// prompt. Devin and Grok expose compaction as a normal agent prompt rather
/// than a dedicated RPC method; compaction output is intentionally left in the
/// parked RPC pending queue so it cannot contaminate the next user turn.
pub fn compact_thread(thread_id: &str) -> Result<bool, WsErr> {
    if has_running_turn(thread_id) {
        return Err(err("cannot compact while a turn is running"));
    }
    let mut parked = {
        let mut parked_map = PARKED.lock().map_err(|_| err("parked map"))?;
        match parked_map.remove(thread_id) {
            Some(parked) => parked,
            None => return Ok(false),
        }
    };
    let session_id = parked.session_id.clone();
    let result = parked
        .rpc
        .call(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": [{"type":"text","text":"/compact"}],
            }),
        )
        .map(|_| true);
    let alive = matches!(parked.child.try_wait(), Ok(None));
    if alive {
        parked.rpc.approval_ctx = None;
        let registered = if let Ok(mut parked_map) = PARKED.lock() {
            parked_map.insert(thread_id.to_string(), parked);
            true
        } else {
            drop_parked(parked);
            false
        };
        if registered {
            crate::parked_lru::register(thread_id, "acp");
        }
    } else {
        let lifecycle_generation = parked.lifecycle_generation.clone();
        drop_parked(parked);
        crate::parked_lru::unregister(thread_id);
        if let Some(lifecycle_generation) = lifecycle_generation.as_deref()
            && let Ok(conn) = open_state_rw()
        {
            crate::orchestration_engine::provider_session_exited(
                &conn,
                thread_id,
                Some(lifecycle_generation),
                &iso_now_ms(),
            );
        }
    }
    result
}

fn acp_usage_snapshot(update: &Value) -> Option<Value> {
    let used = update
        .get("used")
        .and_then(Value::as_i64)
        .filter(|value| *value >= 0)?;
    let max = update
        .get("size")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0);
    let percent = max.map(|max| ((used as f64 / max as f64) * 100.0).clamp(0.0, 100.0));
    let mut usage = json!({"usedTokens": used, "compactsAutomatically": true});
    if let Some(percent) = percent {
        usage["usedPercent"] = json!(percent);
    }
    if let Some(max) = max {
        usage["maxTokens"] = json!(max);
    }
    Some(usage)
}

/// Upstream `readAcpUsdCost`: accept only finite, non-negative USD totals.
fn read_acp_usd_cost(update: &Value) -> Option<f64> {
    let cost = update.get("cost")?.as_object()?;
    let currency = cost.get("currency")?.as_str()?;
    if !currency.eq_ignore_ascii_case("USD") {
        return None;
    }
    let amount = cost.get("amount")?.as_f64()?;
    (amount.is_finite() && amount >= 0.0).then_some(amount)
}

/// Reconstruct the latest valid cumulative session cost the way upstream keeps
/// it on the live ACP session context (`latestSessionCostUsd`). The provider's
/// raw `usage_update` payload is persisted with each usage event, so a late
/// update or the next parked turn can carry the session total forward. The
/// lifecycle generation scopes the total to one live provider process so a
/// fresh session starts without a prior total.
fn acp_session_cost_usd(
    conn: &Connection,
    thread_id: &str,
    session_id: &str,
    lifecycle_generation: Option<&str>,
) -> Option<f64> {
    if session_id.is_empty() {
        return None;
    }
    let generation = lifecycle_generation.filter(|generation| !generation.is_empty());
    let mut statement = conn
        .prepare(
            "SELECT payload_json FROM orchestration_events \
             WHERE aggregate_kind = 'thread' AND stream_id = ?1 \
               AND event_type = 'thread.token-usage.updated' \
               AND json_extract(payload_json, '$.raw.payload.sessionId') = ?2 \
               AND ((?3 IS NULL AND json_extract(payload_json, '$.lifecycleGeneration') IS NULL) \
                    OR json_extract(payload_json, '$.lifecycleGeneration') = ?3) \
             ORDER BY sequence DESC",
        )
        .ok()?;
    let rows = statement
        .query_map(params![thread_id, session_id, generation], |row| {
            row.get::<_, String>(0)
        })
        .ok()?;
    for raw in rows.flatten() {
        let Ok(payload) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(update) = payload.pointer("/raw/payload/update") else {
            continue;
        };
        if let Some(cost) = read_acp_usd_cost(update) {
            return Some(cost);
        }
    }
    None
}

/// Upstream `nonNegativeInteger`: accept only finite non-negative JS numbers
/// and floor them into an integer token count.
fn js_non_negative_integer(value: Option<&Value>) -> Option<i64> {
    let number = value?.as_f64()?;
    if !number.is_finite() || number < 0.0 {
        return None;
    }
    Some(number.floor() as i64)
}

/// Latest context occupancy snapshot for one live ACP session, rebuilt from the
/// persisted `usage_update` runtime event(s). Upstream keeps this on the live
/// session context (`latestContextUsage`) and resets it with the process, so
/// the lookup is scoped by native session id and lifecycle generation.
fn acp_latest_context_usage(
    conn: &Connection,
    thread_id: &str,
    session_id: &str,
    lifecycle_generation: Option<&str>,
) -> Option<Value> {
    if session_id.is_empty() {
        return None;
    }
    let generation = lifecycle_generation.filter(|generation| !generation.is_empty());
    let mut statement = conn
        .prepare(
            "SELECT payload_json FROM orchestration_events \
             WHERE aggregate_kind = 'thread' AND stream_id = ?1 \
               AND event_type = 'thread.token-usage.updated' \
               AND json_extract(payload_json, '$.raw.payload.sessionId') = ?2 \
               AND json_extract(payload_json, '$.raw.payload.update.sessionUpdate') = 'usage_update' \
               AND ((?3 IS NULL AND json_extract(payload_json, '$.lifecycleGeneration') IS NULL) \
                    OR json_extract(payload_json, '$.lifecycleGeneration') = ?3) \
             ORDER BY sequence DESC",
        )
        .ok()?;
    let rows = statement
        .query_map(params![thread_id, session_id, generation], |row| {
            row.get::<_, String>(0)
        })
        .ok()?;
    for raw in rows.flatten() {
        let Ok(payload) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(usage) = payload.get("usage").and_then(Value::as_object) else {
            continue;
        };
        let Some(used_tokens) = usage.get("usedTokens").filter(|value| {
            value
                .as_f64()
                .is_some_and(|number| number.is_finite() && number >= 0.0)
        }) else {
            continue;
        };
        let mut context = serde_json::Map::new();
        context.insert("usedTokens".to_string(), used_tokens.clone());
        for key in ["usedPercent", "maxTokens", "compactsAutomatically"] {
            if let Some(value) = usage.get(key).filter(|value| !value.is_null()) {
                context.insert(key.to_string(), value.clone());
            }
        }
        return Some(Value::Object(context));
    }
    None
}

/// Upstream `cursorPromptUsageSnapshot`: ACP's final PromptResponse usage is a
/// cumulative session counter. It becomes a token usage snapshot for Profile
/// while preserving the latest live context occupancy when Cursor has reported
/// one through `usage_update`.
fn acp_prompt_usage_snapshot(usage: &Value, context_usage: Option<&Value>) -> Option<Value> {
    let object = usage.as_object()?;
    let total_processed_tokens = js_non_negative_integer(object.get("totalTokens"))?;
    let mut snapshot = serde_json::Map::new();
    if let Some(context) = context_usage.and_then(Value::as_object) {
        for (key, value) in context {
            snapshot.insert(key.clone(), value.clone());
        }
    } else {
        snapshot.insert("usedTokens".to_string(), json!(0));
    }
    snapshot.insert(
        "totalProcessedTokens".to_string(),
        json!(total_processed_tokens),
    );
    for (source, target) in [
        ("inputTokens", "inputTokens"),
        ("outputTokens", "outputTokens"),
        ("thoughtTokens", "reasoningOutputTokens"),
        ("cachedReadTokens", "cachedInputTokens"),
        ("cachedWriteTokens", "cacheCreationInputTokens"),
    ] {
        if let Some(value) = js_non_negative_integer(object.get(source)) {
            snapshot.insert(target.to_string(), json!(value));
        }
    }
    Some(Value::Object(snapshot))
}

fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// Upstream ACP `turn.completed` usage payload: every ACP adapter preserves
/// the raw PromptResponse `usage` object when truthy, Antigravity additionally
/// derives `modelUsage`, and all adapters carry the cumulative session cost.
fn acp_turn_completed_usage(
    prompt_response_usage: &Value,
    prompt_model_usage: Option<&Value>,
    session_cost_usd: Option<f64>,
) -> Option<Value> {
    let include_usage = js_truthy(prompt_response_usage);
    if !include_usage && prompt_model_usage.is_none() && session_cost_usd.is_none() {
        return None;
    }
    let mut usage = serde_json::Map::new();
    if include_usage {
        usage.insert("usage".to_string(), prompt_response_usage.clone());
    }
    if let Some(model_usage) = prompt_model_usage {
        usage.insert("modelUsage".to_string(), model_usage.clone());
    }
    if let Some(cost) = session_cost_usd {
        usage.insert("cumulativeCostUsd".to_string(), json!(cost));
    }
    Some(Value::Object(usage))
}

/// Upstream Cursor `onSuccess` metric: a valid PromptResponse usage produces a
/// `thread.token-usage.updated` runtime event and, when projectable, a
/// `context-window.updated` activity. Non-Cursor ACP adapters deliberately do
/// not synthesize a token snapshot from cumulative prompt usage.
fn apply_acp_prompt_usage_snapshot(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
    provider: &str,
    session_id: &str,
    lifecycle_generation: Option<&str>,
    result: &Value,
    context_usage: Option<&Value>,
) -> Result<bool, WsErr> {
    if provider != "cursor" {
        return Ok(false);
    }
    let Some(usage) = result.get("usage") else {
        return Ok(false);
    };
    let Some(snapshot) = acp_prompt_usage_snapshot(usage, context_usage) else {
        return Ok(false);
    };
    let provider_thread_id = (!session_id.is_empty()).then_some(session_id);
    let usage_session = usage_session_id(provider, provider_thread_id, lifecycle_generation);
    let _ = match append_context_window_updated(
        conn,
        thread_id,
        turn_id,
        provider,
        &snapshot,
        usage_session.as_deref(),
    ) {
        Ok(changed) => changed,
        Err(error) => {
            eprintln!("acp_runner: prompt usage activity failed: {}", error.0);
            true
        }
    };
    let mut payload = json!({
        "threadId": thread_id,
        "turnId": turn_id,
        "usage": snapshot,
        "raw": {
            "source": "acp.jsonrpc",
            "method": "session/update",
            "payload": result,
        },
    });
    if let Some(generation) = lifecycle_generation.filter(|generation| !generation.is_empty())
        && let Some(object) = payload.as_object_mut()
    {
        object.insert("lifecycleGeneration".to_string(), json!(generation));
    }
    if let Err(error) = append_event(
        conn,
        thread_id,
        "thread.token-usage.updated",
        &iso_now_ms(),
        payload,
    ) {
        eprintln!("acp_runner: prompt usage event failed: {}", error.0);
    }
    Ok(true)
}

/// Project one ACP `usage_update` through the upstream context-window
/// pipeline: normalize, stamp provider/session, keep consecutive identical
/// activities deduped, and persist the raw usage payload (including any
/// session cost) for `turn.completed` and later late updates. Late updates
/// for finalized turns only append durable activity/events; they never reopen
/// a settled message or turn row.
fn apply_acp_usage_update(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
    provider: &str,
    session_id: &str,
    lifecycle_generation: Option<&str>,
    update: &Value,
    raw_params: Option<&Value>,
    track_turn_usage: bool,
) -> Result<bool, WsErr> {
    let Some(base_usage) = acp_usage_snapshot(update) else {
        return Ok(false);
    };
    if track_turn_usage {
        if let Ok(mut map) = TURN_USAGE.lock() {
            map.insert(turn_id.to_string(), base_usage.clone());
        }
    }
    // Upstream ACP adapters only attach providerRefs.providerThreadId to
    // usage runtime events for Cursor; other ACP adapters emit none.
    let provider_thread_id = (provider == "cursor").then_some(session_id);
    let usage_session = usage_session_id(provider, provider_thread_id, lifecycle_generation);
    let _ = match append_context_window_updated(
        conn,
        thread_id,
        turn_id,
        provider,
        &base_usage,
        usage_session.as_deref(),
    ) {
        Ok(changed) => changed,
        Err(error) => {
            eprintln!("acp_runner: context window activity failed: {}", error.0);
            true
        }
    };
    let mut raw_payload = match raw_params {
        Some(raw) if raw.is_object() => raw.clone(),
        _ => json!({"sessionId": session_id, "update": update}),
    };
    if let Some(object) = raw_payload.as_object_mut() {
        if object.get("sessionId").and_then(Value::as_str).is_none() {
            object.insert("sessionId".to_string(), json!(session_id));
        }
        if object.get("update").is_none() {
            object.insert("update".to_string(), update.clone());
        }
    }
    let mut payload = json!({
        "threadId": thread_id,
        "turnId": turn_id,
        "usage": base_usage,
        "raw": {
            "source": "acp.jsonrpc",
            "method": "session/update",
            "payload": raw_payload,
        },
    });
    if let Some(generation) = lifecycle_generation.filter(|generation| !generation.is_empty())
        && let Some(object) = payload.as_object_mut()
    {
        object.insert("lifecycleGeneration".to_string(), json!(generation));
    }
    if let Err(error) = append_event(
        conn,
        thread_id,
        "thread.token-usage.updated",
        &iso_now_ms(),
        payload,
    ) {
        eprintln!("acp_runner: usage event failed: {}", error.0);
    }
    Ok(true)
}

/// Normalize the ACP end-turn token object into Synara's per-model accounting
/// shape. Antigravity reports these counters for the completed prompt turn;
/// cache fields use the ACP names rather than Claude's names on the wire.
fn acp_prompt_model_usage(usage: &Value, model: &str) -> Option<Value> {
    let object = usage.as_object()?;
    let required = ["totalTokens", "inputTokens", "outputTokens"];
    if required
        .iter()
        .any(|key| object.get(*key).and_then(Value::as_u64).is_none())
    {
        return None;
    }
    let mut row = serde_json::Map::new();
    for key in required {
        row.insert(
            key.to_string(),
            object.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    for (acp_key, synara_key) in [
        ("cachedReadTokens", "cacheReadInputTokens"),
        ("cachedWriteTokens", "cacheCreationInputTokens"),
        ("thoughtTokens", "thoughtTokens"),
    ] {
        if let Some(value) = object.get(acp_key).filter(|value| value.is_u64()) {
            row.insert(synara_key.to_string(), value.clone());
        }
    }
    let model = if model.trim().is_empty() {
        "antigravity"
    } else {
        model
    };
    Some(json!({model: Value::Object(row)}))
}

/// Called after a `thread.turn-start-requested` event is committed for an
/// ACP-capable provider thread. Spawns the runner thread that drives the session.
pub fn start_turn(
    provider: String,
    thread_id: String,
    message_id: String,
    text: String,
    cwd: String,
) {
    crate::hub_outputs::capture_baseline(&thread_id);
    let text = crate::bots::provider_prompt_text(&thread_id, &message_id, &text);
    std::thread::spawn(move || {
        if let Err(e) = run_turn(&provider, &thread_id, &message_id, &text, &cwd) {
            tracing_error(&thread_id, &e);
        }
    });
}

fn tracing_error(thread_id: &str, e: &WsErr) {
    eprintln!("[acp] turn on {thread_id} failed: {}", e.0);
    if let Ok(conn) = open_state_rw() {
        let _ = set_session(&conn, thread_id, "error", Some(""), Some(&e.0), None);
        let (provider_name, runtime_mode) = conn
            .query_row(
                "SELECT provider_name, runtime_mode FROM projection_thread_sessions WHERE thread_id = ?1",
                params![thread_id],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .ok()
            .map(|(provider, runtime)| {
                (
                    provider.unwrap_or_else(|| "acp".to_string()),
                    runtime.unwrap_or_else(|| "full-access".to_string()),
                )
            })
            .unwrap_or_else(|| ("acp".to_string(), "full-access".to_string()));
        let _ = session_set_event(
            &conn,
            thread_id,
            &json!({
                "threadId": thread_id,
                "status": "error",
                "providerName": provider_name,
                "activeTurnId": null,
                "runtimeMode": runtime_mode,
                "lastError": sanitize_session_error_detail(&e.0),
                "updatedAt": iso_now_ms(),
            }),
        );
    }
}

/// Session errors reach the transcript verbatim; provider failures can carry
/// multi-line stderr or serialized protocol payloads. Keep the first
/// meaningful line for the UI and leave the full text in the logs.
fn sanitize_session_error_detail(raw: &str) -> String {
    raw.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("Session error")
        .chars()
        .take(300)
        .collect()
}

struct Rpc {
    stdin: Arc<Mutex<ChildStdin>>,
    reader: BufReader<std::process::ChildStdout>,
    next_id: i64,
    pending: Vec<Value>,
    /// Thread/turn the prompt runs for; enables upstream approval gating
    /// on `session/request_permission`.
    approval_ctx: Option<ApprovalCtx>,
}

#[derive(Clone)]
struct ApprovalCtx {
    thread_id: String,
    turn_id: String,
    cancelled: Arc<AtomicBool>,
    runtime_mode: String,
    interaction_mode: String,
    provider: String,
    user_request: String,
    tool_calls: Arc<Mutex<HashMap<String, Value>>>,
    history: Arc<Mutex<Vec<String>>>,
    /// Shared assistant text state for the active turn, so server-request UI
    /// rows can flush and split text like upstream row-making events.
    assistant_text: Option<Arc<AssistantTextTracker>>,
}

/// Upstream `canonicalRequestTypeFromAcpKind`: every remaining ACP tool kind
/// maps onto the canonical generic tool approval.
fn approval_request_type(acp_kind: &str) -> &'static str {
    match acp_kind {
        "execute" => "exec_command_approval",
        "read" => "file_read_approval",
        "edit" | "delete" | "move" => "file_change_approval",
        _ => "tool_approval",
    }
}

fn approval_request_kind(acp_kind: &str) -> &'static str {
    approval_request_kind_from_type(approval_request_type(acp_kind)).unwrap_or("tool")
}

fn merge_acp_tool_call_update(tracked: &mut Value, update: &Value) {
    let (Some(tracked_obj), Some(update_obj)) = (tracked.as_object_mut(), update.as_object())
    else {
        return;
    };
    for (key, value) in update_obj {
        if key == "sessionUpdate" || value.is_null() {
            continue;
        }
        tracked_obj.insert(key.clone(), value.clone());
    }
}

fn permission_outcome(decision: Option<&str>, options: &[Value], cancelled: bool) -> Value {
    if cancelled {
        return json!({"outcome": "cancelled"});
    }
    match decision {
        Some("accept") | Some("acceptForSession") => {
            let want = if decision == Some("acceptForSession") {
                "allow_always"
            } else {
                "allow_once"
            };
            options
                .iter()
                .find(|o| {
                    o.get("kind")
                        .and_then(Value::as_str)
                        .map(|k| k.contains(want))
                        .unwrap_or(false)
                })
                .or_else(|| {
                    options.iter().find(|o| {
                        o.get("kind")
                            .and_then(Value::as_str)
                            .map(|k| k.contains("allow"))
                            .unwrap_or(false)
                    })
                })
                .or_else(|| options.first())
                .and_then(|o| o.get("optionId").cloned())
                .map(|oid| json!({"outcome": "selected", "optionId": oid}))
                .unwrap_or(json!({"outcome": "cancelled"}))
        }
        Some("decline") | Some("cancel") => options
            .iter()
            .find(|o| {
                o.get("kind")
                    .and_then(Value::as_str)
                    .map(|k| k.contains("reject"))
                    .unwrap_or(false)
            })
            .and_then(|o| o.get("optionId").cloned())
            .map(|oid| json!({"outcome": "selected", "optionId": oid}))
            .unwrap_or(json!({"outcome": "cancelled"})),
        // Timeout without cancellation keeps the existing unattended behavior
        // and picks an allow option so the provider request is not stranded.
        _ => options
            .iter()
            .find(|o| {
                o.get("kind")
                    .and_then(Value::as_str)
                    .map(|k| k.contains("allow"))
                    .unwrap_or(false)
            })
            .or_else(|| options.first())
            .and_then(|o| o.get("optionId").cloned())
            .map(|oid| json!({"outcome": "selected", "optionId": oid}))
            .unwrap_or(json!({"outcome": "cancelled"})),
    }
}

fn compact_tool_history_entry(call: &Value) -> String {
    let tool = call
        .get("title")
        .or_else(|| call.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let args = call
        .get("rawInput")
        .filter(|v| !v.is_null())
        .map(|v| serde_json::to_string(v).unwrap_or_default())
        .unwrap_or_default();
    let result = call
        .get("rawOutput")
        .filter(|v| !v.is_null())
        .or_else(|| call.get("result").filter(|v| !v.is_null()))
        .or_else(|| call.get("output").filter(|v| !v.is_null()))
        .or_else(|| call.get("content").filter(|v| !v.is_null()))
        .map(|v| serde_json::to_string(v).unwrap_or_default())
        .or_else(|| {
            call.get("status")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "in-progress".to_string());
    format!(
        "{}({})
-> {}",
        tool,
        args.chars().take(240).collect::<String>(),
        result
            .chars()
            .rev()
            .take(240)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<String>()
    )
}

fn full_tool_history_entry(call: &Value) -> String {
    let tool = call
        .get("title")
        .or_else(|| call.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let args = call
        .get("rawInput")
        .filter(|v| !v.is_null())
        .map(|v| serde_json::to_string(v).unwrap_or_default())
        .unwrap_or_default();
    let result = call
        .get("rawOutput")
        .filter(|v| !v.is_null())
        .or_else(|| call.get("result").filter(|v| !v.is_null()))
        .or_else(|| call.get("output").filter(|v| !v.is_null()))
        .or_else(|| call.get("content").filter(|v| !v.is_null()))
        .map(|v| serde_json::to_string(v).unwrap_or_default())
        .or_else(|| {
            call.get("status")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "in-progress".to_string());
    format!("{}({})\n-> {}", tool, args, result)
}

fn finish_turn_history(ctx: &ApprovalCtx) {
    let retain = ctx.runtime_mode == "auto"
        && local_auto_gate_provider(&ctx.provider)
        && crate::server_settings::current()
            .get("autoEngine")
            .and_then(Value::as_str)
            .unwrap_or("native")
            == "local";
    if !retain {
        if let Ok(mut calls) = ctx.tool_calls.lock() {
            calls.clear();
        }
        return;
    }
    let entries = ctx
        .tool_calls
        .lock()
        .map(|mut calls| {
            let mut ordered: Vec<_> = calls.values().cloned().collect();
            ordered.sort_by_key(|call| {
                call.get("_synaraOrder")
                    .and_then(Value::as_u64)
                    .unwrap_or(u64::MAX)
            });
            let entries = ordered
                .iter()
                .map(compact_tool_history_entry)
                .collect::<Vec<_>>();
            calls.clear();
            entries
        })
        .unwrap_or_default();
    if entries.is_empty() {
        return;
    }
    if let Ok(mut history) = ctx.history.lock() {
        history.extend(entries);
        let excess = history.len().saturating_sub(32);
        if excess > 0 {
            history.drain(..excess);
        }
    }
}

fn merge_tracked_tool_call(request: &mut Value, tracked: &Value) {
    let (Some(request_obj), Some(tracked_obj)) = (request.as_object_mut(), tracked.as_object())
    else {
        return;
    };
    let tracked_kind = tracked_obj.get("kind").and_then(Value::as_str);
    let request_kind = request_obj.get("kind").and_then(Value::as_str);
    if tracked_kind == Some("execute") || request_kind.is_none() || request_kind == Some("unknown")
    {
        if let Some(kind) = tracked_kind {
            request_obj.insert("kind".to_string(), json!(kind));
        }
    }
    let request_title = request_obj.get("title").and_then(Value::as_str);
    if request_title.is_none() || matches!(request_title, Some("Tool" | "Tool call")) {
        if let Some(title) = tracked_obj.get("title") {
            request_obj.insert("title".to_string(), title.clone());
        }
    }
    for key in ["rawInput", "rawOutput", "content", "locations"] {
        if !request_obj.contains_key(key) {
            if let Some(value) = tracked_obj.get(key) {
                request_obj.insert(key.to_string(), value.clone());
            }
        }
    }
}

impl Rpc {
    fn write_raw(&self, msg: &Value) -> Result<(), WsErr> {
        let mut s = self.stdin.lock().map_err(|_| err("acp stdin lock"))?;
        s.write_all(msg.to_string().as_bytes())
            .and_then(|_| s.write_all(b"\n"))
            .and_then(|_| s.flush())
            .map_err(|e| err(format!("acp write: {e}")))
    }

    fn read_msg(&mut self) -> Result<Value, WsErr> {
        loop {
            let mut line = String::new();
            let n = self
                .reader
                .read_line(&mut line)
                .map_err(|e| err(format!("acp read: {e}")))?;
            if n == 0 {
                return Err(err("acp provider closed stdout"));
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(trimmed) {
                Ok(v) => return Ok(v),
                Err(_) => continue,
            }
        }
    }

    /// Complete JSON lines already sitting in the BufReader's internal buffer.
    /// After a terminal prompt response this lets late notifications that
    /// arrived in the same read chunk reach the finalized turn's tracker.
    fn take_buffered_notifications(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        loop {
            let next = {
                let chunk = match self.reader.fill_buf() {
                    Ok(chunk) => chunk,
                    Err(_) => break,
                };
                let Some(pos) = chunk.iter().position(|byte| *byte == b'\n') else {
                    break;
                };
                let line = String::from_utf8_lossy(&chunk[..pos]).trim().to_string();
                Some((line, pos + 1))
            };
            let Some((line, consumed)) = next else {
                break;
            };
            self.reader.consume(consumed);
            if line.is_empty() {
                continue;
            }
            if let Ok(value) = serde_json::from_str::<Value>(&line) {
                out.push(value);
            }
        }
        out
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, WsErr> {
        let id = self.next_id;
        self.next_id += 1;
        self.write_raw(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let route_late = method != "session/load";
        loop {
            let v = self.read_msg()?;
            if v.get("id").and_then(Value::as_i64) == Some(id)
                && (v.get("result").is_some() || v.get("error").is_some())
            {
                if let Some(e) = v.get("error") {
                    return Err(err(format!(
                        "acp {method} error: {}",
                        e.get("message").and_then(Value::as_str).unwrap_or("?")
                    )));
                }
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
            if route_late && v.get("method").is_some() && route_late_acp_notification(&v) {
                continue;
            }
            self.pending.push(v);
        }
    }

    /// Read messages until the response to the call arrives, streaming
    /// notifications to `on_notify`. Returns the result value.
    fn call_streaming<F>(
        &mut self,
        method: &str,
        params: Value,
        cancelled: &Arc<AtomicBool>,
        mut on_notify: F,
    ) -> Result<Value, WsErr>
    where
        F: FnMut(&Value),
    {
        let id = self.next_id;
        self.next_id += 1;
        self.write_raw(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        // `pending` holds notifications received while an earlier call waited
        // for its response — e.g. the transcript replay `session/load` emits.
        // Answer any queued server→client requests but drop the notifications:
        // replayed chunks must not leak into the new turn's message.
        for v in std::mem::take(&mut self.pending) {
            if v.get("method").is_some() && v.get("id").is_some() {
                self.dispatch_incoming(&v, &mut on_notify)?;
            } else if v.get("method").and_then(Value::as_str) == Some("session/update") {
                // Late updates for an already-finalized turn are claimed before
                // the replay/notification remainder is dropped.
                let _ = route_late_acp_notification(&v);
            }
        }
        loop {
            let v = self.read_msg()?;
            if v.get("id").and_then(Value::as_i64) == Some(id)
                && (v.get("result").is_some() || v.get("error").is_some())
            {
                if let Some(e) = v.get("error") {
                    if cancelled.load(Ordering::SeqCst) {
                        return Ok(json!({"stopReason": "cancelled"}));
                    }
                    return Err(err(format!(
                        "acp {method} error: {}",
                        e.get("message").and_then(Value::as_str).unwrap_or("?")
                    )));
                }
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
            self.dispatch_incoming(&v, &mut on_notify)?;
        }
    }

    /// Server→client requests get a reply; notifications go to the streamer.
    fn dispatch_incoming<F>(&mut self, v: &Value, on_notify: &mut F) -> Result<(), WsErr>
    where
        F: FnMut(&Value),
    {
        let method = v.get("method").and_then(Value::as_str).unwrap_or("");
        match method {
            "session/request_permission" => {
                // Upstream gates these behind an approval card except in
                // full-access mode, which resolves them automatically
                // (resolveAcpFullAccessPermissionOutcome). With a turn
                // context the request becomes a pending interaction and
                // the runner blocks on the user's decision; without one
                // (replay) fall back to auto-approving.
                if let Some(ctx) = self.approval_ctx.clone() {
                    if ctx.runtime_mode == "full-access" {
                        self.reply_auto(v)?;
                    } else {
                        self.handle_permission(v, &ctx)?;
                    }
                } else {
                    self.reply_auto(v)?;
                }
            }
            "cursor/ask_question" => {
                if let Some(ctx) = self.approval_ctx.clone() {
                    self.handle_cursor_ask_question(v, &ctx)?;
                } else if let Some(rid) = v.get("id").cloned() {
                    self.write_raw(&json!({
                        "jsonrpc": "2.0",
                        "id": rid,
                        "result": {"answers": {}},
                    }))?;
                }
            }
            "cursor/create_plan" => {
                let params = v.get("params").cloned().unwrap_or(Value::Null);
                if let Some(ctx) = self.approval_ctx.clone() {
                    let plan_markdown = params
                        .get("plan")
                        .and_then(Value::as_str)
                        .filter(|t| !t.is_empty())
                        .unwrap_or("# Plan\n\n(Cursor did not supply plan text.)");
                    if let Ok(c) = open_state_rw() {
                        let _ = append_activity(
                            &c,
                            &ctx.thread_id,
                            &ctx.turn_id,
                            "info",
                            "turn.proposed.completed",
                            "Plan proposed",
                            &json!({
                                "planId": uuid_v4(),
                                "planMarkdown": plan_markdown,
                                "providerPayload": params,
                                "source": "acp.cursor.extension",
                                "method": "cursor/create_plan",
                            }),
                        );
                    }
                }
                if let Some(rid) = v.get("id").cloned() {
                    let _ = self.write_raw(&json!({
                        "jsonrpc": "2.0",
                        "id": rid,
                        "result": {"accepted": true},
                    }));
                }
            }
            "cursor/update_todos" => {
                let params = v.get("params").cloned().unwrap_or(Value::Null);
                if let Some(ctx) = self.approval_ctx.clone() {
                    let steps: Vec<Value> = params
                        .get("todos")
                        .and_then(Value::as_array)
                        .map(|todos| {
                            todos
                                .iter()
                                .filter_map(|t| {
                                    let step = t
                                        .get("content")
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|x| !x.is_empty())
                                        .or_else(|| {
                                            t.get("title")
                                                .and_then(Value::as_str)
                                                .map(str::trim)
                                                .filter(|x| !x.is_empty())
                                        })?;
                                    let status =
                                        match t.get("status").and_then(Value::as_str).unwrap_or("")
                                        {
                                            s if s.contains("completed") || s.contains("done") => {
                                                "completed"
                                            }
                                            s if s.contains("progress") || s.contains("doing") => {
                                                "inProgress"
                                            }
                                            _ => "pending",
                                        };
                                    Some(json!({"step": step, "status": status}))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    if let Ok(c) = open_state_rw() {
                        let _ = append_activity(
                            &c,
                            &ctx.thread_id,
                            &ctx.turn_id,
                            "info",
                            "turn.plan.updated",
                            "Plan updated",
                            &json!({
                                "plan": steps,
                                "providerPayload": params,
                                "source": "acp.cursor.extension",
                                "method": "cursor/update_todos",
                            }),
                        );
                    }
                }
                // Cursor CLI sends this as a request with an id; older clients
                // send a bare notification. Reply only when a reply is expected.
                if let Some(rid) = v.get("id").cloned() {
                    let _ = self.write_raw(&json!({
                        "jsonrpc": "2.0",
                        "id": rid,
                        "result": {"accepted": true},
                    }));
                }
            }
            "fs/read_text_file"
            | "fs/write_text_file"
            | "terminal/create"
            | "terminal/output"
            | "terminal/wait_for_exit"
            | "terminal/kill"
            | "terminal/release" => {
                if let Some(rid) = v.get("id").cloned() {
                    let _ = self.write_raw(&json!({
                        "jsonrpc": "2.0",
                        "id": rid,
                        "error": {"code": -32601, "message": "not supported by synara host"},
                    }));
                }
            }
            _ => on_notify(v),
        }
        Ok(())
    }

    /// Reply to a request_permission picking the most permissive option —
    /// upstream's full-access auto-approval and the replay fallback.
    fn reply_auto(&mut self, v: &Value) -> Result<(), WsErr> {
        if let Some(rid) = v.get("id").cloned() {
            let option_id = auto_pick_option(v)
                .map(|o| o.get("optionId").cloned().unwrap_or(Value::Null))
                .unwrap_or(Value::Null);
            self.write_raw(&json!({
                "jsonrpc": "2.0",
                "id": rid,
                "result": {"outcome": {"outcome": "selected", "optionId": option_id}},
            }))?;
        }
        Ok(())
    }

    /// cursor/ask_question: the interactive extension upstream routes through
    /// user-input.requested/resolved runtime events. Persist a userInput
    /// pending interaction, block on the user's decision (or cancel/timeout),
    /// then answer the agent with the collected answers keyed by question id.
    fn handle_cursor_ask_question(
        &mut self,
        v: &Value,
        ctx: &ApprovalCtx,
    ) -> Result<(), WsErr> {
        let params = v.get("params").cloned().unwrap_or(Value::Null);
        let Some(rid) = v.get("id").cloned() else {
            return Ok(());
        };
        let questions: Vec<Value> = params
            .get("questions")
            .and_then(Value::as_array)
            .map(|qs| {
                qs.iter()
                    .map(|q| {
                        let options: Vec<Value> = q
                            .get("options")
                            .and_then(Value::as_array)
                            .map(|os| {
                                os.iter()
                                    .filter_map(|o| {
                                        o.get("label").and_then(Value::as_str).map(|l| {
                                            json!({"label": l, "description": l})
                                        })
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        let options = if options.is_empty() {
                            vec![json!({"label": "OK", "description": "Continue"})]
                        } else {
                            options
                        };
                        json!({
                            "id": q.get("id").cloned().unwrap_or(Value::Null),
                            "header": "Question",
                            "question": q.get("prompt").cloned().unwrap_or(Value::Null),
                            "multiSelect": q.get("allowMultiple").and_then(Value::as_bool).unwrap_or(false),
                            "options": options,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        if questions.is_empty() {
            self.write_raw(&json!({
                "jsonrpc": "2.0",
                "id": rid,
                "error": {"code": -32602, "message": "cursor/ask_question did not include a renderable question."},
            }))?;
            return Ok(());
        }
        // The question card is a timeline row (upstream user-input.requested
        // is row-making): close the current assistant segment before it.
        if let Some(assistant_text) = ctx.assistant_text.as_deref() {
            assistant_text.flush_as_row_boundary();
        }
        let request_id = uuid_v4();
        let now = iso_now_ms();
        if let Ok(c) = open_state_rw() {
            let _ = c.execute_batch("PRAGMA busy_timeout = 5000;");
            let lifecycle_generation =
                crate::orchestration_engine::current_provider_lifecycle_generation(
                    &c,
                    &ctx.thread_id,
                );
            let _ = c.execute(
                "INSERT OR REPLACE INTO projection_pending_interactions                  (interaction_kind, request_id, thread_id, turn_id, lifecycle_generation, status, decision, response_command_id, response_requested_at, created_at, resolved_at)                  VALUES ('userInput', ?1, ?2, ?3, ?4, 'pending', NULL, NULL, NULL, ?5, NULL)",
                rusqlite::params![
                    request_id,
                    ctx.thread_id,
                    ctx.turn_id,
                    lifecycle_generation,
                    now
                ],
            );
            let mut activity_payload = json!({
                "requestId": request_id,
                "questions": questions,
                "providerMethod": "cursor/ask_question",
                "providerPayload": params,
            });
            if let Some(generation) = lifecycle_generation.as_deref() {
                activity_payload["lifecycleGeneration"] = json!(generation);
            }
            let _ = append_activity(
                &c,
                &ctx.thread_id,
                &ctx.turn_id,
                "info",
                "user-input.requested",
                "User input requested",
                &activity_payload,
            );
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        let mut answers_json: Option<String> = None;
        while answers_json.is_none() {
            if ctx.cancelled.load(Ordering::SeqCst) || std::time::Instant::now() >= deadline {
                answers_json = Some("{}".to_string());
                break;
            }
            if let Ok(c) = open_state_rw() {
                match c.query_row(
                    "SELECT decision FROM projection_pending_interactions                      WHERE thread_id=?1 AND request_id=?2 AND interaction_kind='userInput'",
                    rusqlite::params![ctx.thread_id, request_id],
                    |r| r.get::<_, Option<String>>(0),
                ) {
                    Ok(Some(value)) => answers_json = Some(value),
                    Ok(None) => {}
                    Err(_) => answers_json = Some("{}".to_string()),
                }
            }
            if answers_json.is_none() {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
        }
        let answers: Value = answers_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or(json!({}));
        if let Err(error) = self.write_raw(&json!({
            "jsonrpc": "2.0",
            "id": rid,
            "result": {"answers": answers},
        })) {
            let _ = crate::orchestration_engine::journal_claimed_interaction_response_failure(
                &ctx.thread_id,
                "userInput",
                &request_id,
                &error.0,
                "uncertain",
            );
            return Err(error);
        }
        if let Ok(c) = open_state_rw() {
            let _ = append_activity(
                &c,
                &ctx.thread_id,
                &ctx.turn_id,
                "info",
                "user-input.resolved",
                "User input resolved",
                &json!({"requestId": request_id, "answers": answers}),
            );
        }
        Ok(())
    }

    /// Upstream approval gating (pendingInteractions + approval.requested/
    /// approval.resolved activities): persist the request, then block until
    /// the user's `thread.approval.respond` decision lands on the row, the
    /// turn is cancelled, or the wait times out. Declined/cancelled turns
    /// reply ACP `outcome: "cancelled"` unless a reject option exists.
    fn handle_permission(&mut self, v: &Value, ctx: &ApprovalCtx) -> Result<(), WsErr> {
        let params = v.get("params").cloned().unwrap_or(Value::Null);
        let mut tool_call = params.get("toolCall").cloned().unwrap_or(Value::Null);
        if let Some(tool_call_id) = tool_call
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            if let Ok(tool_calls) = ctx.tool_calls.lock() {
                if let Some(tracked) = tool_calls.get(&tool_call_id) {
                    merge_tracked_tool_call(&mut tool_call, tracked);
                }
            }
        }
        let acp_tool_call_id = tool_call
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let request_id = acp_tool_call_id.clone().unwrap_or_else(uuid_v4);
        let title = tool_call
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Tool call")
            .to_string();
        let options = params
            .get("options")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let acp_kind = tool_call.get("kind").and_then(Value::as_str).unwrap_or("");
        let request_type = approval_request_type(acp_kind);
        let request_kind = approval_request_kind(acp_kind);
        if ctx.cancelled.load(Ordering::SeqCst) {
            if let Some(rid) = v.get("id").cloned() {
                crate::orchestration_engine::write_claimed_interaction_response(
                    &ctx.thread_id,
                    "approval",
                    &request_id,
                    "uncertain",
                    || {
                        self.write_raw(&json!({
                            "jsonrpc": "2.0",
                            "id": rid,
                            "result": {"outcome": {"outcome": "cancelled"}},
                        }))
                    },
                )?;
            }
            return Ok(());
        }
        let history = {
            let prior = ctx
                .history
                .lock()
                .map(|history| history.clone())
                .unwrap_or_default();
            let current = ctx
                .tool_calls
                .lock()
                .map(|calls| {
                    let mut entries: Vec<_> = calls
                        .iter()
                        .filter(|(id, _)| id.as_str() != request_id)
                        .map(|(_, call)| call.clone())
                        .collect();
                    entries.sort_by_key(|call| {
                        call.get("_synaraOrder")
                            .and_then(Value::as_u64)
                            .unwrap_or(u64::MAX)
                    });
                    entries
                        .iter()
                        .map(full_tool_history_entry)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            prior
                .into_iter()
                .chain(current)
                .enumerate()
                .map(|(index, entry)| format!("[{}] {}", index + 1, entry))
                .collect::<Vec<_>>()
                .join("\n")
        };
        if let Some(outcome) = crate::auto_gate::decide_permission(
            &ctx.provider,
            &ctx.runtime_mode,
            Some(&title),
            tool_call.get("rawInput"),
            &options,
            &ctx.user_request,
            &history,
        ) {
            if let Some(rid) = v.get("id").cloned() {
                let outcome = if ctx.cancelled.load(Ordering::SeqCst) {
                    json!({"outcome":"cancelled"})
                } else {
                    outcome
                };
                crate::orchestration_engine::write_claimed_interaction_response(
                    &ctx.thread_id,
                    "approval",
                    &request_id,
                    "uncertain",
                    || {
                        self.write_raw(&json!({
                            "jsonrpc": "2.0",
                            "id": rid,
                            "result": {"outcome": outcome},
                        }))
                    },
                )?;
            }
            return Ok(());
        }
        // The approval card is a timeline row: flush text emitted before the
        // request and split any text the agent streams afterward.
        if let Some(assistant_text) = ctx.assistant_text.as_deref() {
            assistant_text.flush_as_row_boundary();
        }
        let mut lifecycle_generation: Option<String> = None;
        if let Ok(c) = open_state_rw() {
            let _ = c.execute_batch("PRAGMA busy_timeout = 5000;");
            let now = iso_now_ms();
            lifecycle_generation = crate::orchestration_engine::current_provider_lifecycle_generation(
                &c,
                &ctx.thread_id,
            );
            if let Err(e) = c.execute(
                "INSERT OR REPLACE INTO projection_pending_interactions \
                 (interaction_kind, request_id, thread_id, turn_id, \
                  lifecycle_generation, status, decision, \
                  response_command_id, response_requested_at, \
                  created_at, resolved_at) \
                 VALUES ('approval', ?1, ?2, ?3, ?4, 'pending', NULL, \
                  NULL, NULL, ?5, NULL)",
                params![
                    request_id,
                    ctx.thread_id,
                    ctx.turn_id,
                    lifecycle_generation,
                    now
                ],
            ) {
                eprintln!("acp_runner: pending approval insert: {e}");
            }
            // Devin ACP can omit title/rawInput on reverse permission requests
            // and carry only its stable permission rule in `_meta`. MCP rules
            // are exact tool identities; Exec rules are only the executable
            // (`Exec(python3)`), too broad to act as a cache key or card label.
            let permission_rule = tool_call
                .get("_meta")
                .or_else(|| tool_call.get("meta"))
                .and_then(|m| m.get("cognition.ai/permissionRule"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|rule| rule.starts_with("mcp__") && rule.len() > 5)
                .map(str::to_string);
            let card_label = permission_rule.clone().unwrap_or_else(|| title.clone());
            let mut payload = json!({
                "requestId": request_id,
                "requestKind": request_kind,
                "requestType": request_type,
                "toolName": card_label,
            });
            if !card_label.is_empty() {
                payload["detail"] = json!(truncate_activity_detail(&card_label));
            }
            if let Some(tool_call_id) = acp_tool_call_id.as_deref() {
                payload["toolCallId"] = json!(tool_call_id);
            }
            if let Some(available) = params
                .get("sessionApprovalAvailable")
                .and_then(Value::as_bool)
            {
                payload["sessionApprovalAvailable"] = json!(available);
            }
            if let Some(generation) = lifecycle_generation.as_deref() {
                payload["lifecycleGeneration"] = json!(generation);
            }
            for (key, value) in requested_mcp_tool_call_presentation(request_type, &params) {
                payload[key] = value;
            }
            if let Some(rule) = permission_rule {
                payload["permissionRule"] = json!(rule);
            }
            if let Err(e) = append_activity(
                &c,
                &ctx.thread_id,
                &ctx.turn_id,
                "approval",
                "approval.requested",
                approval_requested_summary(Some(request_kind)),
                &payload,
            ) {
                eprintln!("acp_runner: approval activity: {}", e.0);
            }
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        let mut decision: Option<String> = None;
        while decision.is_none() {
            if ctx.cancelled.load(Ordering::SeqCst) || std::time::Instant::now() >= deadline {
                break;
            }
            if let Ok(c) = open_state_rw() {
                match c.query_row(
                    "SELECT decision FROM projection_pending_interactions \
                     WHERE thread_id=?1 AND request_id=?2 \
                     AND interaction_kind='approval'",
                    params![ctx.thread_id, request_id],
                    |r| r.get::<_, Option<String>>(0),
                ) {
                    Ok(d) => {
                        if let Some(d) = d {
                            decision = Some(d);
                        }
                    }
                    // Row gone without a decision — treat as cancelled.
                    Err(_) => decision = Some("cancel".to_string()),
                }
            }
            if decision.is_none() {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
        }
        let outcome = permission_outcome(
            decision.as_deref(),
            &options,
            ctx.cancelled.load(Ordering::SeqCst),
        );
        let write_result = if let Some(rid) = v.get("id").cloned() {
            let outcome = if ctx.cancelled.load(Ordering::SeqCst) {
                json!({"outcome":"cancelled"})
            } else {
                outcome
            };
            self.write_raw(&json!({
                "jsonrpc": "2.0",
                "id": rid,
                "result": {"outcome": outcome},
            }))
        } else {
            Ok(())
        };
        if let Err(error) = write_result {
            let _ = crate::orchestration_engine::journal_claimed_interaction_response_failure(
                &ctx.thread_id,
                "approval",
                &request_id,
                &error.0,
                "uncertain",
            );
            return Err(error);
        }
        if let Ok(c) = open_state_rw() {
            let mut payload = json!({
                "requestId": request_id,
                "requestKind": request_kind,
                "requestType": request_type,
                "decision": decision,
            });
            if let Some(generation) = lifecycle_generation.as_deref() {
                payload["lifecycleGeneration"] = json!(generation);
            }
            if let Some(tool_call_id) = acp_tool_call_id.as_deref() {
                payload["toolCallId"] = json!(tool_call_id);
            }
            if let Err(e) = append_activity(
                &c,
                &ctx.thread_id,
                &ctx.turn_id,
                "approval",
                "approval.resolved",
                "Approval resolved",
                &payload,
            ) {
                eprintln!("acp_runner: approval resolved activity: {}", e.0);
            }
        }
        Ok(())
    }
}

/// Fallback pick for replayed permission requests: the first "allow"
/// option so replay does not strand on a request that was already
/// answered in the original session.
fn auto_pick_option(v: &Value) -> Option<Value> {
    let options = v
        .pointer("/params/options")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    options
        .iter()
        .find(|o| {
            o.get("kind")
                .and_then(Value::as_str)
                .map(|k| k.contains("allow_always"))
                .unwrap_or(false)
        })
        .or_else(|| {
            options.iter().find(|o| {
                o.get("kind")
                    .and_then(Value::as_str)
                    .map(|k| k.contains("allow_once"))
                    .unwrap_or(false)
            })
        })
        .or_else(|| options.first())
        .cloned()
}

// Port of upstream resolveRequestedModeId (DevinAdapter): pick the ACP
// session mode matching the thread's runtime/interaction mode.
// plan -> ["plan", "architect"], approval-required/Devin auto -> smart
// with accept-edits/code and "ask everytime" fallbacks, otherwise ->
// ["bypass", "full access"]. Exact normalized match first, then
// whole-token; plan only ever takes the exact match (fail-closed).
fn acp_mode_norm(s: &str) -> String {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn acp_mode_matches<'a>(
    modes: &'a [Value],
    aliases: &[&str],
    whole_token: bool,
) -> Option<&'a Value> {
    modes.iter().find(|m| {
        let id = acp_mode_norm(m.get("id").and_then(Value::as_str).unwrap_or(""));
        let name = acp_mode_norm(m.get("name").and_then(Value::as_str).unwrap_or(""));
        aliases.iter().any(|a| {
            let a = acp_mode_norm(a);
            if id == a || name == a {
                return true;
            }
            whole_token
                && a.split(' ')
                    .all(|tok| id.split(' ').any(|t| t == tok) || name.split(' ').any(|t| t == tok))
        })
    })
}

fn devin_acp_provider(provider: &str) -> bool {
    matches!(provider, "devin" | "devinCloud")
}

fn local_auto_gate_provider(provider: &str) -> bool {
    matches!(
        provider,
        "devin" | "devinCloud" | "cursor" | "antigravity" | "grok" | "droid" | "omp"
        | "copilot" | "acp"
    )
}

fn native_auto_acp_provider(provider: &str) -> bool {
    devin_acp_provider(provider) || provider == "antigravity"
}

fn resolve_acp_mode(
    provider: &str,
    mode_state: &Value,
    runtime_mode: &str,
    interaction_mode: &str,
    auto_engine: &str,
) -> Result<Option<String>, String> {
    let local_auto = auto_engine == "local" && local_auto_gate_provider(provider);
    if runtime_mode == "auto" && !native_auto_acp_provider(provider) && !local_auto {
        return Err(format!(
            "Provider \"{provider}\" does not support Auto runtime mode. Auto is available only for Codex, Claude Code, Devin and Antigravity."
        ));
    }
    let modes = mode_state
        .get("availableModes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let current = mode_state
        .get("currentModeId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let supervised = runtime_mode == "approval-required"
        || (devin_acp_provider(provider) && runtime_mode == "auto" && !local_auto);
    let required_by = if interaction_mode == "plan" {
        Some("plan interaction mode")
    } else if runtime_mode == "auto" {
        Some("runtime mode \"auto\"")
    } else if supervised {
        Some("runtime mode \"approval-required\"")
    } else {
        None
    };
    if modes.is_empty() {
        return match required_by {
            Some(r) => Err(format!(
                "Requested {r} requires the ACP session to expose modes, but none were reported."
            )),
            None => Ok(None),
        };
    }
    let target = if interaction_mode == "plan" {
        acp_mode_matches(&modes, &["plan", "architect"], false)
    } else if runtime_mode == "auto" && local_auto {
        // The local gate needs permission traffic. Devin Ask is read-only and
        // starves it, so prefer the most permissive mode that still surfaces
        // non-edit actions, then Smart; never widen to bypass.
        acp_mode_matches(&modes, &["accept-edits", "code"], false)
            .or_else(|| acp_mode_matches(&modes, &["smart"], false))
            .or_else(|| acp_mode_matches(&modes, &["accept-edits", "code"], true))
    } else if provider == "antigravity" && runtime_mode == "auto" {
        // agy 1.5.4+ exposes its own reviewed Auto mode over ACP. Enterprise
        // accounts can omit it; in that case degrade to supervised Default,
        // never to accept-edits or an unrestricted mode.
        acp_mode_matches(&modes, &["auto"], false)
            .or_else(|| acp_mode_matches(&modes, &["default", "request-review"], false))
    } else if provider == "antigravity"
        && matches!(runtime_mode, "approval-required" | "full-access")
    {
        // Keep both supervised modes out of agy's startup Auto default. For
        // approval-required, Default forwards permission requests to Synara.
        // For full-access the process also launches with agy's documented
        // --dangerously-skip-permissions flag, so Default is only the stable
        // baseline underneath that explicit unrestricted policy.
        acp_mode_matches(&modes, &["default", "request-review"], false)
    } else if supervised {
        // Devin's Smart mode is its native reviewer. Falling back to Accept
        // Edits or Ask Everytime only adds prompts; never fall through to bypass.
        acp_mode_matches(&modes, &["smart"], false)
            .or_else(|| acp_mode_matches(&modes, &["accept-edits", "code"], false))
            .or_else(|| acp_mode_matches(&modes, &["ask everytime", "ask every time"], false))
            .or_else(|| acp_mode_matches(&modes, &["accept-edits", "code"], true))
    } else {
        acp_mode_matches(&modes, &["bypass", "full access"], true)
    };
    match target {
        Some(m) => {
            let id = m
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if id == current {
                Ok(None)
            } else {
                Ok(Some(id))
            }
        }
        None => match required_by {
            Some(r) => Err(format!(
                "Requested {r} does not match any available ACP mode. Available modes: {}",
                modes
                    .iter()
                    .map(|m| format!(
                        "{} ({})",
                        m.get("id").and_then(Value::as_str).unwrap_or("?"),
                        m.get("name").and_then(Value::as_str).unwrap_or("?")
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            None => Ok(None),
        },
    }
}

fn generic_acp_instance_config(instance_id: Option<&str>) -> Option<Value> {
    let settings = crate::server_settings::current();
    crate::provider_instances::resolve_instance(&settings, instance_id, Some("acp"))
        .map(|instance| instance.config)
}

fn apply_generic_acp_instance_launch(
    launch: &mut AcpLaunchProfile,
    instance_id: Option<&str>,
) -> Result<(), WsErr> {
    let Some(config) = generic_acp_instance_config(instance_id) else {
        return Err(err("Provider instance for generic ACP was not found."));
    };
    let command = config
        .get("command")
        .and_then(Value::as_str)
        .or_else(|| config.get("binaryPath").and_then(Value::as_str))
        .unwrap_or("")
        .trim();
    if command.is_empty() {
        return Err(err(
            "Generic ACP provider instance needs a `command` (or legacy `binaryPath`).",
        ));
    }
    launch.process_binary = executable_override(&["SYNARA_ACP_CLI", "ACP_BINARY_PATH"])
        .unwrap_or_else(|| command.to_string());
    launch.binary = resolve_provider_binary(command, &["SYNARA_ACP_CLI", "ACP_BINARY_PATH"], &[]);
    launch.args = config
        .get("args")
        .and_then(Value::as_array)
        .map(|args| {
            args.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_else(|| vec!["acp".to_string()]);
    Ok(())
}

fn generic_acp_config_string(instance_id: Option<&str>, key: &str, default: &str) -> String {
    generic_acp_instance_config(instance_id)
        .and_then(|config| {
            config
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| default.to_string())
}

fn set_generic_acp_model_config(
    rpc: &mut Rpc,
    session_id: &str,
    instance_id: Option<&str>,
    model: &str,
) -> Result<(), WsErr> {
    let config_id = generic_acp_config_string(instance_id, "modelConfigId", "model");
    rpc.call(
        "session/set_config_option",
        json!({"sessionId": session_id, "configId": config_id, "value": model}),
    )?;
    Ok(())
}

fn set_generic_acp_effort_config(
    rpc: &mut Rpc,
    session_id: &str,
    instance_id: Option<&str>,
    effort: &str,
) -> Result<(), WsErr> {
    let config_id = generic_acp_config_string(instance_id, "effortConfigId", "thinking");
    rpc.call(
        "session/set_config_option",
        json!({"sessionId": session_id, "configId": config_id, "value": effort}),
    )?;
    Ok(())
}

fn apply_generic_acp_session_configuration(
    rpc: &mut Rpc,
    session_id: &str,
    instance_id: Option<&str>,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
) -> Result<(), WsErr> {
    if let Some(model) = model.map(str::trim).filter(|value| !value.is_empty()) {
        set_generic_acp_model_config(rpc, session_id, instance_id, model)?;
    }
    if let Some(effort) = reasoning_effort
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        set_generic_acp_effort_config(rpc, session_id, instance_id, effort)?;
    }
    Ok(())
}

fn run_turn(
    provider: &str,
    thread_id: &str,
    message_id: &str,
    text: &str,
    cwd: &str,
) -> Result<(), WsErr> {
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;

    let stored_session: Option<String> = conn
        .query_row(
            "SELECT provider_thread_id FROM projection_thread_sessions WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .ok()
        .flatten()
        .or_else(|| crate::provider_resume::imported_session_id(&conn, thread_id, provider));

    let turn_id = uuid_v4();
    let assistant_msg_id = uuid_v4();
    let now = iso_now_ms();
    let mut plan_source = adopt_or_insert_turn(
        &conn,
        thread_id,
        &turn_id,
        message_id,
        &assistant_msg_id,
        &now,
    )?;
    let assistant_delivery_mode = turn_start_delivery_mode(&conn, thread_id, message_id);
    let text_tracker = Arc::new(AssistantTextTracker::new(
        assistant_delivery_mode == "buffered",
        thread_id,
        &assistant_msg_id,
        &turn_id,
    ));
    // The turn-start event already persisted the command's runtimeMode on
    // the session row; reuse it for every session-set event this turn
    // emits so replay_session_projection keeps the value (an event
    // without runtimeMode would erase the column).
    let turn_runtime_mode: String = conn
        .query_row(
            "SELECT runtime_mode FROM projection_thread_sessions WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| "full-access".to_string());
    conn.execute(
        "INSERT OR REPLACE INTO projection_thread_sessions \
         (thread_id, status, provider_name, provider_session_id, provider_thread_id, \
          active_turn_id, last_error, updated_at, runtime_mode) \
         VALUES (?1, 'running', ?5, NULL, ?2, ?3, NULL, ?4, \
          COALESCE((SELECT runtime_mode FROM projection_thread_sessions WHERE thread_id = ?1), 'full-access'))",
        params![thread_id, stored_session, turn_id, now, provider],
    )
    .map_err(|e| err(format!("session start: {e}")))?;
    session_set_event(
        &conn,
        thread_id,
        &json!({
            "threadId": thread_id,
            "status": "running",
            "providerName": provider,
            "activeTurnId": turn_id,
            "runtimeMode": turn_runtime_mode,
            "lastError": null,
            "updatedAt": now,
        }),
    )?;
    if !crate::orchestration_engine::usage_limit_provider_turn_started(
        &conn, thread_id, &turn_id,
    ) {
        return Ok(());
    }

    let cwd = if !cwd.is_empty() && !std::path::Path::new(&cwd).is_dir() {
        eprintln!("acp_runner: workspace missing on disk: {cwd} — falling back to home");
        std::env::var("HOME").unwrap_or_default()
    } else {
        cwd.to_string()
    };
    let cwd = if cwd.is_empty() {
        std::env::var("HOME").unwrap_or_else(|_| "/".to_string())
    } else {
        cwd
    };
    let model_value: Value = conn
        .query_row(
            "SELECT model_selection_json FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or(Value::Null);
    let selected_model = selected_acp_model(provider, &model_value);
    let reasoning_effort: Option<String> = model_value
        .pointer("/options/reasoningEffort")
        .and_then(Value::as_str)
        .or_else(|| model_value.get("reasoningEffort").and_then(Value::as_str))
        .map(str::to_string);
    let omp_thinking_level = model_value
        .pointer("/options/thinkingLevel")
        .and_then(Value::as_str)
        .or_else(|| model_value.get("thinkingLevel").and_then(Value::as_str))
        .or(reasoning_effort.as_deref())
        .map(str::to_string);
    let additional_dirs: Vec<String> = conn
        .query_row(
            "SELECT p.additional_folders_json FROM projection_projects p              JOIN projection_threads t ON t.project_id = p.project_id              WHERE t.thread_id = ?1",
            params![thread_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|entry| {
            entry
                .as_str()
                .map(str::to_string)
                .or_else(|| entry.get("path").and_then(Value::as_str).map(str::to_string))
        })
        .collect();
    let launch = acp_launch_profile_ex(
        provider,
        &turn_runtime_mode,
        selected_model.as_deref(),
        reasoning_effort.as_deref(),
        &additional_dirs,
    )
    .ok_or_else(|| {
        err(format!(
            "Provider \"{provider}\" does not support ACP stdio"
        ))
    })?;
    let mut launch = launch;
    let launch_instance_id = model_value
        .get("instanceId")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(provider);
    if provider == "acp" {
        apply_generic_acp_instance_launch(
            &mut launch,
            model_value.get("instanceId").and_then(Value::as_str),
        )?;
    }
    apply_provider_instance_binary_path(
        &mut launch,
        provider,
        model_value.get("instanceId").and_then(Value::as_str),
    );
    apply_devin_instance_launch(
        &mut launch,
        provider,
        model_value.get("instanceId").and_then(Value::as_str),
        selected_model.as_deref(),
    )?;

    let launch_key = acp_launch_key(
        provider,
        Some(launch_instance_id),
        selected_model.as_deref(),
        &turn_runtime_mode,
        &cwd,
    );

    // Reuse the live process parked by the previous turn of this thread
    // when it is still alive and the spawn-fixed inputs are unchanged.
    let parked = PARKED
        .lock()
        .ok()
        .and_then(|mut map| map.remove(thread_id))
        .and_then(|mut p| {
            let alive = matches!(p.child.try_wait(), Ok(None));
            if alive && p.launch_key == launch_key {
                Some(p)
            } else {
                if alive {
                    eprintln!(
                        "acp_runner: discarding parked {provider} session \
                         (launch inputs changed)"
                    );
                }
                drop_parked(p);
                None
            }
        });

    let cancelled = Arc::new(AtomicBool::new(false));
    let interaction_mode = conn
        .query_row(
            "SELECT interaction_mode FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get::<_, String>(0),
        )
        .unwrap_or_else(|_| "default".to_string());

    let mut active_model_out = selected_model.clone();
    let mut active_effort_out = reasoning_effort.clone();
    let session_generation: Option<String>;
    let (mut child, mut rpc, stdin, reused_session_id) = match parked {
        Some(mut p) => {
            session_generation = if p.lifecycle_generation.is_none() {
                match crate::orchestration_engine::provider_session_started(
                    &conn,
                    thread_id,
                    provider,
                    &turn_runtime_mode,
                    &iso_now_ms(),
                ) {
                    Ok(generation) => Some(generation),
                    Err(error) => {
                        drop_parked(p);
                        return Err(error);
                    }
                }
            } else {
                crate::orchestration_engine::current_provider_lifecycle_generation(
                    &conn, thread_id,
                )
            };
            active_model_out = p.active_model.clone();
            active_effort_out = p.active_effort.clone();
            let stdin = p.rpc.stdin.clone();
            let history = p.history.clone();
            p.rpc.approval_ctx = Some(ApprovalCtx {
                thread_id: thread_id.to_string(),
                turn_id: turn_id.clone(),
                cancelled: cancelled.clone(),
                runtime_mode: turn_runtime_mode.clone(),
                interaction_mode: interaction_mode.clone(),
                provider: provider.to_string(),
                user_request: text.to_string(),
                tool_calls: Arc::new(Mutex::new(HashMap::new())),
                history,
                assistant_text: Some(text_tracker.clone()),
            });
            let session_id = p.session_id.clone();
            (p.child, p.rpc, stdin, Some(session_id))
        }
        None => {
            ensure_devin_cloud_cli_ready(
                provider,
                &launch,
                model_value.get("instanceId").and_then(Value::as_str),
            )?;
            let mut launch_wrapped = {
                let mut b = launch.process_binary.clone();
                let mut a = launch.args.clone();
                let _ = crate::devcontainer::apply_to_launch(&cwd, &mut b, &mut a);
                (b, a)
            };
            let mut command = provider_process_command_for_provider_instance(
                provider,
                &launch_wrapped.0,
                model_value.get("instanceId").and_then(Value::as_str),
                Some(std::path::Path::new(&cwd)),
            )?;
            command
                .args(&launch_wrapped.1)
                .current_dir(&cwd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            for (key, value) in &launch.env {
                command.env(key, value);
            }
            let spawn_result = command.spawn();
            let mut child: Child = match spawn_result {
                Ok(c) => c,
                Err(e) => {
                    let _ = set_turn_state(&conn, thread_id, &turn_id, "error", true);
                    let msg = format!(
                        "could not launch `{}` for {} ACP: {e}",
                        launch.process_binary, launch.display_name
                    );
                    let _ = set_session(&conn, thread_id, "error", Some(""), Some(&msg), None);
                    return Err(err(msg));
                }
            };
            let child_stdin = child.stdin.take().ok_or_else(|| err("acp stdin"))?;
            let stdout = child.stdout.take().ok_or_else(|| err("acp stdout"))?;
            let stdin = Arc::new(Mutex::new(child_stdin));
            session_generation = Some(crate::orchestration_engine::provider_session_started(
                &conn,
                thread_id,
                provider,
                &turn_runtime_mode,
                &iso_now_ms(),
            )?);
            let rpc = Rpc {
                stdin: stdin.clone(),
                reader: BufReader::new(stdout),
                next_id: 1,
                pending: Vec::new(),
                approval_ctx: Some(ApprovalCtx {
                    thread_id: thread_id.to_string(),
                    turn_id: turn_id.clone(),
                    cancelled: cancelled.clone(),
                    runtime_mode: turn_runtime_mode.clone(),
                    interaction_mode: interaction_mode.clone(),
                    provider: provider.to_string(),
                    user_request: text.to_string(),
                    tool_calls: Arc::new(Mutex::new(HashMap::new())),
                    history: Arc::new(Mutex::new(Vec::new())),
                    assistant_text: Some(text_tracker.clone()),
                }),
            };
            (child, rpc, stdin, None)
        }
    };

    let mut session_id_out = String::new();
    let mut prompt_response_result = Value::Null;
    let mut prompt_response_usage = Value::Null;
    let mut devin_plan_file_path: Option<String> = if reused_session_id.is_some() {
        DEVIN_PLAN_PATHS
            .lock()
            .ok()
            .and_then(|map| map.get(thread_id).cloned())
    } else {
        None
    };
    let mut plan_response_text = String::new();
    let result = (|| -> Result<String, WsErr> {
        let session_id = if let Some(sid) = reused_session_id.clone() {
            // The parked process already completed initialize/authenticate
            // and session setup. Devin's `session/set_model` method is absent
            // in current CLIs, so live model changes use the `model` config
            // option channel; failure is explicit rather than silently
            // prompting on the previous model.
            if provider == "devin" {
                if let Some(desired) = selected_model.as_deref() {
                    if active_model_out.as_deref() != Some(desired) {
                        rpc.call(
                            "session/set_config_option",
                            json!({"sessionId": sid, "configId": "model", "value": desired}),
                        )
                        .map_err(|e| {
                            err(format!(
                                "Devin could not switch the live session to model '{desired}': {}. Start a new thread to use this model.",
                                e.0
                            ))
                        })?;
                        active_model_out = Some(desired.to_string());
                    }
                }
                apply_devin_model_config_options(
                    &mut rpc,
                    &sid,
                    &model_value,
                    selected_model.as_deref(),
                )?;
            }
            if provider == "acp" {
                let instance_id = model_value.get("instanceId").and_then(Value::as_str);
                if let Some(desired) = selected_model
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    if active_model_out.as_deref() != Some(desired) {
                        set_generic_acp_model_config(&mut rpc, &sid, instance_id, desired)?;
                        active_model_out = Some(desired.to_string());
                    }
                }
                if let Some(desired) = reasoning_effort
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    if active_effort_out.as_deref() != Some(desired) {
                        set_generic_acp_effort_config(&mut rpc, &sid, instance_id, desired)?;
                        active_effort_out = Some(desired.to_string());
                    }
                }
            }
            sid
        } else {
            let initialize_result = rpc.call(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {
                        "fs": {"readTextFile": false, "writeTextFile": false},
                        "terminal": false,
                    },
                    "clientInfo": {"name": "synara", "version": "1.0.0"},
                }),
            )?;
            if devin_acp_provider(provider) {
                if let Ok(mut map) = MID_TURN_PROMPTS.lock() {
                    map.insert(
                        thread_id.to_string(),
                        devin_supports_mid_turn_prompts(&initialize_result),
                    );
                }
            }
            let auth_methods = initialize_result
                .get("authMethods")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mcp_servers = if provider != "devinCloud"
                && initialize_result
                    .pointer("/agentCapabilities/mcpCapabilities/http")
                    .and_then(Value::as_bool)
                    == Some(true)
            {
                json!([{
                    "type": "http",
                    "name": "synara",
                    "url": crate::agent_gateway_mcp::agent_gateway_url(),
                    "headers": [{
                        "name": "Authorization",
                        "value": format!(
                            "Bearer {}",
                            crate::agent_gateway_mcp::issue_thread_token(&thread_id)
                        ),
                    }],
                }])
            } else {
                json!([])
            };

            // Session setup: load the stored provider session when one
            // exists, otherwise create a fresh one. An auth-required failure
            // triggers one ACP `authenticate` round with the provider's
            // preferred method and a single retry, mirroring the upstream
            // runtime's authentication phase.
            let try_setup = |rpc: &mut Rpc| -> Result<(String, Value, Option<String>), WsErr> {
                if let Some(sid) = stored_session.as_deref() {
                    match rpc.call(
                        "session/load",
                        json!({"sessionId": sid, "cwd": cwd, "mcpServers": mcp_servers}),
                    ) {
                        Ok(res) => {
                            let mode_state = res.get("modes").cloned().unwrap_or(Value::Null);
                            return Ok((
                                sid.to_string(),
                                mode_state,
                                devin_plan_file_path_from_session_meta(&res),
                            ));
                        }
                        Err(e) => {
                            if is_auth_required_error(&e) {
                                return Err(e);
                            }
                            let res = rpc.call(
                                "session/new",
                                json!({"cwd": cwd, "mcpServers": mcp_servers}),
                            )?;
                            let mode_state = res.get("modes").cloned().unwrap_or(Value::Null);
                            let id = res
                                .get("sessionId")
                                .and_then(Value::as_str)
                                .ok_or_else(|| err("session/new returned no sessionId"))?
                                .to_string();
                            return Ok((
                                id,
                                mode_state,
                                devin_plan_file_path_from_session_meta(&res),
                            ));
                        }
                    }
                }
                let res = rpc.call(
                    "session/new",
                    json!({"cwd": cwd, "mcpServers": mcp_servers}),
                )?;
                let mode_state = res.get("modes").cloned().unwrap_or(Value::Null);
                let id = res
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .ok_or_else(|| err("session/new returned no sessionId"))?
                    .to_string();
                Ok((id, mode_state, devin_plan_file_path_from_session_meta(&res)))
            };
            let (session_id, mode_state, setup_plan_path) = match try_setup(&mut rpc) {
                Ok(ok) => ok,
                Err(e) if is_auth_required_error(&e) && !auth_methods.is_empty() => {
                    let configured = (provider == "acp")
                        .then(|| {
                            generic_acp_config_string(
                                model_value.get("instanceId").and_then(Value::as_str),
                                "authMethodId",
                                "",
                            )
                        })
                        .filter(|value| !value.is_empty());
                    let Some(method) = configured.or_else(|| select_auth_method(provider, &auth_methods)) else {
                        return Err(e);
                    };
                    let auth_payload = if devin_acp_provider(provider) {
                        devin_auth_payload(&auth_methods)
                            .unwrap_or_else(|| json!({"methodId": method}))
                    } else {
                        json!({"methodId": method})
                    };
                    rpc.call("authenticate", auth_payload)?;
                    try_setup(&mut rpc)?
                }
                Err(e) => return Err(e),
            };

            if devin_acp_provider(provider) {
                devin_plan_file_path = setup_plan_path;
                if let Some(path) = devin_plan_file_path.clone() {
                    if let Ok(mut map) = DEVIN_PLAN_PATHS.lock() {
                        map.insert(thread_id.to_string(), path);
                    }
                }
            }

            // Upstream applyDevinSessionConfiguration: translate the thread's
            // runtime/interaction mode into an ACP session mode before the
            // first prompt (plan -> plan/architect, approval-required ->
            // accept-edits/code/"ask everytime", otherwise bypass/full access).
            let ctx_mode = rpc
                .approval_ctx
                .as_ref()
                .map(|c| (c.runtime_mode.clone(), c.interaction_mode.clone()))
                .unwrap_or_default();
            match resolve_acp_mode(
                provider,
                &mode_state,
                &ctx_mode.0,
                &ctx_mode.1,
                crate::server_settings::current()
                    .get("autoEngine")
                    .and_then(Value::as_str)
                    .unwrap_or("native"),
            ) {
                Ok(Some(mode_id)) => {
                    if devin_acp_provider(provider)
                        && matches!(ctx_mode.0.as_str(), "approval-required" | "auto")
                        && acp_mode_norm(&mode_id) != "smart"
                    {
                        let summary = format!(
                            "Devin Smart mode is not available in this session (running in \"{mode_id}\" instead), so approval prompts may be more frequent. Update the Devin CLI to get Smart approvals."
                        );
                        let _ = append_activity(
                            &conn,
                            thread_id,
                            &turn_id,
                            "warning",
                            "runtime",
                            &summary,
                            &json!({"provider": provider, "mode": mode_id}),
                        );
                    }
                    if let Err(e) = rpc.call(
                        "session/set_mode",
                        json!({"sessionId": session_id, "modeId": mode_id}),
                    ) {
                        eprintln!("acp_runner: session/set_mode failed: {}", e.0);
                    }
                }
                Ok(None) => {}
                Err(issue) => {
                    let _ = set_turn_state(&conn, thread_id, &turn_id, "error", true);
                    let _ = set_session(&conn, thread_id, "error", Some(""), Some(&issue), None);
                    return Err(err(issue));
                }
            }
            if provider == "devin" {
                apply_devin_model_config_options(
                    &mut rpc,
                    &session_id,
                    &model_value,
                    selected_model.as_deref(),
                )?;
            }
            if provider == "omp" {
                apply_omp_session_configuration(
                    &mut rpc,
                    &session_id,
                    selected_model.as_deref(),
                    omp_thinking_level.as_deref(),
                )?;
                apply_omp_interaction_mode(&mut rpc, &session_id, &ctx_mode.1);
            }
            if provider == "droid" {
                apply_droid_session_configuration(
                    &mut rpc,
                    &session_id,
                    selected_model.as_deref(),
                    reasoning_effort.as_deref(),
                )?;
                apply_droid_interaction_mode(&mut rpc, &session_id, &ctx_mode.1, &ctx_mode.0);
            }
            if provider == "cursor" {
                apply_cursor_session_configuration(&mut rpc, &session_id, &model_value);
            }
            if provider == "antigravity" {
                apply_antigravity_session_configuration(
                    &mut rpc,
                    &session_id,
                    selected_model.as_deref(),
                    reasoning_effort.as_deref(),
                )?;
            }
            if provider == "acp" {
                apply_generic_acp_session_configuration(
                    &mut rpc,
                    &session_id,
                    model_value.get("instanceId").and_then(Value::as_str),
                    selected_model.as_deref(),
                    reasoning_effort.as_deref(),
                )?;
            }
            session_id
        };
        session_id_out = session_id.clone();

        {
            let mut map = RUNNING.lock().map_err(|_| err("running map"))?;
            map.insert(
                thread_id.to_string(),
                RunningTurn {
                    stdin: stdin.clone(),
                    session_id: session_id.clone(),
                    cancelled: cancelled.clone(),
                    interaction_mode: interaction_mode.clone(),
                },
            );
        }
        let _active_assistant_guard =
            register_active_assistant_tracker(thread_id, text_tracker.clone());

        set_session(
            &conn,
            thread_id,
            "running",
            Some(&turn_id),
            None,
            Some(&session_id),
        )?;

        let reasoning = Arc::new(AcpReasoningTracker::new(thread_id, &turn_id));
        let reasoning_stream = reasoning.clone();
        let mut last_flush = std::time::Instant::now();
        let tid = thread_id.to_string();
        let t_id = turn_id.clone();
        let approval_tool_calls = rpc.approval_ctx.as_ref().map(|ctx| ctx.tool_calls.clone());
        let attachments = crate::provider_attachments::message_attachments(thread_id, message_id)?;
        let prompt_text = crate::provider_attachments::append_file_attachments_prompt_block(
            text,
            &attachments,
            false,
        );
        let mut prompt_parts = Vec::new();
        if !prompt_text.trim().is_empty() {
            prompt_parts.push(json!({"type": "text", "text": prompt_text}));
        }
        prompt_parts.extend(crate::provider_attachments::image_blocks(&attachments)?);
        if prompt_parts.is_empty() {
            return Err(err("turn requires non-empty text or attachments"));
        }
        let attachments_dir = crate::provider_attachments::attachments_dir();
        // The new prompt is the next turn lifecycle boundary: settle any late
        // buffered text still held by the previous finalized turn.
        if let Err(e) = settle_late_acp_assistants_for_thread(&conn, thread_id, &attachments_dir)
        {
            eprintln!("acp_runner: late assistant settle failed: {}", e.0);
        }
        let result = match rpc.call_streaming(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": prompt_parts,
            }),
            &cancelled,
            |v| {
                if v.get("method").and_then(Value::as_str) != Some("session/update") {
                    return;
                }
                plan_source.started(&conn, thread_id);
                let mut update = v.pointer("/params/update").cloned().unwrap_or(Value::Null);
                normalize_devin_fast_context_update(provider, &mut update);
                let kind = update
                    .get("sessionUpdate")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                // Every ACP runtime event consumes one monotonic provider
                // sequence; text chunks carry their event's sequence so segment
                // boundaries are ordered across messages and turns.
                let runtime_sequence = next_provider_runtime_sequence();
                let row_making_update = matches!(kind, "tool_call" | "tool_call_update");
                if row_making_update {
                    text_tracker.flush_pending();
                    text_tracker.mark_row_boundary();
                }
                match kind {
                    "agent_message_chunk" => {
                        if let Ok(c) = open_state_rw() {
                            if let Err(e) = reasoning_stream.close_segment(&c, "completed") {
                                eprintln!("acp_runner: reasoning activity failed: {}", e.0);
                            }
                        }
                        if let Some(t) = update.pointer("/content/text").and_then(Value::as_str) {
                            text_tracker.push_chunk(t, &iso_now_ms(), runtime_sequence);
                            if interaction_mode == "plan" && plan_response_text.len() < 512 * 1024 {
                                plan_response_text.push_str(t);
                            }
                        }
                    }
                    "agent_thought_chunk" => {
                        let text = update
                            .pointer("/content/text")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if let Ok(c) = open_state_rw() {
                            if let Err(e) = reasoning_stream.push_chunk(&c, text) {
                                eprintln!("acp_runner: reasoning activity failed: {}", e.0);
                            }
                        }
                    }
                    "tool_call" => {
                        if let (Some(tool_calls), Some(tool_call_id)) = (
                            approval_tool_calls.as_ref(),
                            update.get("toolCallId").and_then(Value::as_str),
                        ) {
                            if let Ok(mut map) = tool_calls.lock() {
                                let mut tracked = update.clone();
                                tracked["_synaraOrder"] = json!(map.len() + 1);
                                map.insert(tool_call_id.to_string(), tracked);
                            }
                        }
                        let title = update
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("Tool call");
                        let kind_name =
                            update.get("kind").and_then(Value::as_str).unwrap_or("tool");
                        if let Ok(c) = open_state_rw() {
                            if let Err(e) =
                                append_activity(&c, &tid, &t_id, "tool", kind_name, title, &update)
                            {
                                eprintln!("acp_runner: activity failed: {}", e.0);
                            }
                        }
                    }
                    "plan" => {
                        // ACP plan snapshot → upstream `turn.tasks.updated`
                        // activity ({tasks:[{task,status}]}); statuses map
                        // pending/in_progress/completed → pending/inProgress/
                        // completed. Snapshots are cumulative, one row per turn.
                        if let Some(entries) = update.get("entries").and_then(Value::as_array) {
                            let tasks: Vec<Value> = entries
                                .iter()
                                .filter_map(|e| {
                                    let task = e
                                        .get("content")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string();
                                    if task.is_empty() {
                                        return None;
                                    }
                                    let status = match e
                                        .get("status")
                                        .and_then(Value::as_str)
                                        .unwrap_or("pending")
                                    {
                                        "in_progress" => "inProgress",
                                        "completed" => "completed",
                                        _ => "pending",
                                    };
                                    Some(json!({ "task": task, "status": status }))
                                })
                                .collect();
                            let payload = json!({ "tasks": tasks });
                            if let Ok(c) = open_state_rw() {
                                if let Err(e) = append_activity(
                                    &c,
                                    &tid,
                                    &t_id,
                                    "info",
                                    "turn.tasks.updated",
                                    "Task list updated",
                                    &payload,
                                ) {
                                    eprintln!("acp_runner: plan activity failed: {}", e.0);
                                }
                            }
                        }
                    }
                    "usage_update" => {
                        if let Ok(c) = open_state_rw() {
                            let raw_params = v.get("params").cloned().unwrap_or(Value::Null);
                            if let Err(e) = apply_acp_usage_update(
                                &c,
                                &tid,
                                &t_id,
                                provider,
                                &session_id,
                                session_generation.as_deref(),
                                &update,
                                Some(&raw_params),
                                true,
                            ) {
                                eprintln!("acp_runner: usage update failed: {}", e.0);
                            }
                        }
                    }
                    "tool_call_update" => {
                        if let (Some(tool_calls), Some(tool_call_id)) = (
                            approval_tool_calls.as_ref(),
                            update.get("toolCallId").and_then(Value::as_str),
                        ) {
                            if let Ok(mut map) = tool_calls.lock() {
                                if let Some(tracked) = map.get_mut(tool_call_id) {
                                    merge_acp_tool_call_update(tracked, &update);
                                } else {
                                    let mut tracked = update.clone();
                                    tracked["_synaraOrder"] = json!(map.len() + 1);
                                    map.insert(tool_call_id.to_string(), tracked);
                                }
                            }
                        }
                        let status = update.get("status").and_then(Value::as_str).unwrap_or("");
                        // Upstream pullRequestCommandDetection: when a finished
                        // command created a PR with `gh pr create`, link it even
                        // if the agent forgot the link tool.
                        if status == "completed" {
                            let mut merged = update.clone();
                            if let (Some(tool_calls), Some(tool_call_id)) = (
                                approval_tool_calls.as_ref(),
                                update.get("toolCallId").and_then(Value::as_str),
                            ) {
                                if let Ok(map) = tool_calls.lock() {
                                    if let Some(tracked) = map.get(tool_call_id) {
                                        if let (Some(base), Some(extra)) =
                                            (tracked.as_object(), merged.as_object_mut())
                                        {
                                            for (k, v) in base {
                                                extra.entry(k.clone()).or_insert_with(|| v.clone());
                                            }
                                        }
                                    }
                                }
                            }
                            let urls =
                                crate::pr_command_detection::detect_created_pull_request_urls(
                                    "command_execution",
                                    Some("completed"),
                                    &json!({ "item": merged }),
                                );
                            if !urls.is_empty() {
                                let tid2 = tid.clone();
                                std::thread::spawn(move || {
                                    crate::pr_command_detection::link_command_created_pull_requests(
                                        &tid2, urls,
                                    );
                                });
                            }
                        }
                        if status == "failed" {
                            let title = update
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or("Tool call failed");
                            if let Ok(c) = open_state_rw() {
                                if let Err(e) = append_activity(
                                    &c, &tid, &t_id, "error", "tool", title, &update,
                                ) {
                                    eprintln!("acp_runner: error activity failed: {}", e.0);
                                }
                            }
                        }
                    }
                    _ => {}
                }
                if text_tracker.has_pending() && last_flush.elapsed().as_millis() >= 200 {
                    text_tracker.flush_pending();
                    last_flush = std::time::Instant::now();
                }
            },
        ) {
            Ok(result) => {
                plan_source.started(&conn, thread_id);
                result
            }
            Err(error) => {
                // Session exit/error still flushes the buffered or pending
                // assistant text and settles reasoning as failed before the
                // turn is marked errored.
                if let Ok(conn) = open_state_rw()
                    && let Err(settle_error) = reasoning_stream.close_segment(&conn, "failed")
                {
                    eprintln!(
                        "acp_runner: reasoning settle failed on error: {}",
                        settle_error.0
                    );
                }
                if let Err(settle_error) = text_tracker.finish() {
                    eprintln!(
                        "acp_runner: final settle failed on error: {}",
                        settle_error.0
                    );
                }
                return Err(error);
            }
        };
        if devin_acp_provider(provider) && interaction_mode == "plan" {
            let file_markdown = devin_plan_file_path
                .as_deref()
                .and_then(read_devin_plan_file);
            let (markdown, plan_source) = match file_markdown {
                Some(markdown) => (Some(markdown), "devin.planFile"),
                None => (
                    extract_proposed_plan_markdown(&plan_response_text),
                    "devin.proposedPlanTag",
                ),
            };
            if let Some(plan_markdown) = markdown {
                let now = iso_now_ms();
                let plan_id = uuid_v4();
                let plan = json!({
                    "id": plan_id,
                    "turnId": turn_id,
                    "planMarkdown": plan_markdown,
                    "implementedAt": Value::Null,
                    "implementationThreadId": Value::Null,
                    "createdAt": now,
                    "updatedAt": now,
                });
                if let Ok(c) = open_state_rw() {
                    let _ = crate::orchestration_engine::upsert_proposed_plan_projection(
                        thread_id, &plan,
                    );
                    let _ = append_activity(
                        &c,
                        thread_id,
                        &turn_id,
                        "info",
                        "turn.proposed.completed",
                        "Plan proposed",
                        &json!({
                            "planId": plan_id,
                            "plan": plan,
                            "source": plan_source,
                        }),
                    );
                }
            }
        }
        let cancelled_result = cancelled.load(Ordering::SeqCst)
            || result.get("stopReason").and_then(Value::as_str) == Some("cancelled");
        let reasoning_status = if cancelled_result {
            "failed"
        } else {
            "completed"
        };
        if let Ok(conn) = open_state_rw()
            && let Err(settle_error) = reasoning.close_segment(&conn, reasoning_status)
        {
            eprintln!("acp_runner: reasoning settle failed: {}", settle_error.0);
        }
        if let Err(e) = text_tracker.finish() {
            eprintln!("acp_runner: final settle failed: {}", e.0);
        }
        // Hold this finalized tracker for late provider notifications until
        // the next turn lifecycle boundary or process drop settles them.
        if !session_id_out.is_empty() {
            register_late_acp_assistant(
                thread_id,
                &session_id_out,
                provider,
                session_generation.as_deref(),
                text_tracker.clone(),
                Some(reasoning.clone()),
            );
        }
        for late in rpc.take_buffered_notifications() {
            let _ = route_late_acp_notification(&late);
        }
        prompt_response_result = result.clone();
        prompt_response_usage = result.get("usage").cloned().unwrap_or(Value::Null);
        Ok(result
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or("end_turn")
            .to_string())
    })();

    if let Some(ctx) = rpc.approval_ctx.as_ref() {
        finish_turn_history(ctx);
    }
    if let Ok(mut map) = RUNNING.lock() {
        map.remove(thread_id);
    }
    let cancelled_flag = cancelled.load(Ordering::SeqCst);
    // Park the live process for the next turn when the prompt completed
    // normally: upstream keeps one authenticated agent process per session
    // alive, so the next turn prompts the same session instead of paying
    // spawn + initialize + authenticate + transcript replay again. On
    // errors or interruptions the session state is uncertain, so the
    // process is torn down and the next turn falls back to session/load.
    let parkable = matches!(&result, Ok(reason) if reason != "cancelled")
        && !cancelled_flag
        && !session_id_out.is_empty()
        && matches!(child.try_wait(), Ok(None));
    let mut session_exited = !parkable;
    if !parkable {
        // An exiting or errored session has no later lifecycle boundary:
        // settle any held late buffered text now instead of losing it.
        if let Ok(conn) = open_state_rw() {
            let attachments_dir = crate::provider_attachments::attachments_dir();
            let _ = settle_late_acp_assistants_for_thread(&conn, thread_id, &attachments_dir);
        }
        clear_late_acp_assistants_for_thread(thread_id);
    }
    if parkable {
        let history = rpc
            .approval_ctx
            .as_ref()
            .map(|ctx| ctx.history.clone())
            .unwrap_or_else(|| Arc::new(Mutex::new(Vec::new())));
        if let Ok(mut map) = PARKED.lock() {
            map.insert(
                thread_id.to_string(),
                ParkedSession {
                    child,
                    rpc,
                    session_id: session_id_out.clone(),
                    launch_key,
                    lifecycle_generation: session_generation.clone(),
                    active_model: active_model_out.clone(),
                    active_effort: active_effort_out.clone(),
                    history,
                },
            );
        } else {
            let _ = child.kill();
            let _ = child.wait();
            session_exited = true;
        }
    } else {
        let _ = child.kill();
        let _ = child.wait();
    }

    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    let captured_usage = TURN_USAGE
        .lock()
        .ok()
        .and_then(|mut map| map.remove(&turn_id));
    let prompt_model_usage = if provider == "antigravity" {
        acp_prompt_model_usage(
            &prompt_response_usage,
            selected_model.as_deref().unwrap_or(""),
        )
    } else {
        None
    };
    let session_cost_usd =
        acp_session_cost_usd(&conn, thread_id, &session_id_out, session_generation.as_deref());
    let activity_usage = acp_turn_completed_usage(
        &prompt_response_usage,
        prompt_model_usage.as_ref(),
        session_cost_usd,
    );
    match result {
        Ok(reason) => {
            if provider == "cursor" {
                let context_usage = acp_latest_context_usage(
                    &conn,
                    thread_id,
                    &session_id_out,
                    session_generation.as_deref(),
                )
                .or_else(|| captured_usage.clone());
                if let Err(error) = apply_acp_prompt_usage_snapshot(
                    &conn,
                    thread_id,
                    &turn_id,
                    provider,
                    &session_id_out,
                    session_generation.as_deref(),
                    &prompt_response_result,
                    context_usage.as_ref(),
                ) {
                    eprintln!("acp_runner: prompt usage snapshot failed: {}", error.0);
                }
            }
            let interrupted = cancelled_flag || reason == "cancelled";
            let state = if interrupted {
                "interrupted"
            } else {
                "completed"
            };
            let status = if interrupted { "interrupted" } else { "ready" };
            crate::claude_runner::write_turn_completed_activity(
                &conn,
                thread_id,
                &turn_id,
                state,
                provider,
                activity_usage.as_ref(),
                None,
            );
            set_turn_state(&conn, thread_id, &turn_id, state, true)?;
            set_session(&conn, thread_id, status, Some(""), None, None)?;
            session_set_event(
                &conn,
                thread_id,
                &json!({
                    "threadId": thread_id,
                    "status": status,
                    "providerName": provider,
                    "activeTurnId": null,
                    "runtimeMode": turn_runtime_mode,
                    "lastError": null,
                    "updatedAt": iso_now_ms(),
                }),
            )?;
            crate::orchestration_engine::provider_turn_ended(
                &conn, thread_id, &turn_id, state,
            );
            if session_exited {
                crate::orchestration_engine::provider_session_exited(
                    &conn,
                    thread_id,
                    session_generation.as_deref(),
                    &iso_now_ms(),
                );
            }
            crate::orchestration_engine::continue_queued_turn(thread_id);
            Ok(())
        }
        Err(e) => {
            let (state, status) = if cancelled_flag {
                ("interrupted", "interrupted")
            } else {
                ("error", "error")
            };
            crate::claude_runner::write_turn_completed_activity(
                &conn,
                thread_id,
                &turn_id,
                state,
                provider,
                activity_usage.as_ref(),
                None,
            );
            set_turn_state(&conn, thread_id, &turn_id, state, true)?;
            set_session(&conn, thread_id, status, Some(""), Some(&e.0), None)?;
            session_set_event(
                &conn,
                thread_id,
                &json!({
                    "threadId": thread_id,
                    "status": status,
                    "providerName": provider,
                    "activeTurnId": null,
                    "runtimeMode": turn_runtime_mode,
                    "lastError": sanitize_session_error_detail(&e.0),
                    "updatedAt": iso_now_ms(),
                }),
            )?;
            crate::orchestration_engine::provider_turn_ended(
                &conn, thread_id, &turn_id, state,
            );
            if session_exited {
                crate::orchestration_engine::provider_session_exited(
                    &conn,
                    thread_id,
                    session_generation.as_deref(),
                    &iso_now_ms(),
                );
            }
            if cancelled_flag {
                crate::orchestration_engine::continue_queued_turn(thread_id);
            }
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn available_commands_from_update_notification_matches_omp_shape() {
        assert_eq!(
            available_commands_from_setup_result(&json!({
                "availableCommands": [{"name": "help", "description": "Show help"}]
            })),
            vec![json!({"name": "help", "description": "Show help"})]
        );
        let message = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "session-1",
                "update": {
                    "sessionUpdate": "available_commands_update",
                    "availableCommands": [
                        {"name": " compact ", "description": "Compact context"},
                        {"name": "no-description", "description": "   "},
                        {"name": "   "}
                    ]
                }
            }
        });
        assert_eq!(
            available_commands_from_update_notification(&message),
            Some(vec![
                json!({"name": "compact", "description": "Compact context"}),
                json!({"name": "no-description"}),
            ])
        );
        assert!(available_commands_from_update_notification(&json!({
            "method": "session/update",
            "params": {"update": {"sessionUpdate": "agent_message_chunk"}}
        }))
        .is_none());
    }

    #[test]
    fn acp_command_poll_returns_late_non_empty_commands() {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<Value>>();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            let _ = tx.send(Vec::new());
            std::thread::sleep(std::time::Duration::from_millis(40));
            let _ = tx.send(vec![json!({"name": "late", "description": "Late command"})]);
        });
        let started = std::time::Instant::now();
        let commands = await_available_commands(
            Vec::new(),
            Some(&rx),
            ACP_COMMAND_DISCOVERY_POLL_TIMEOUT,
            ACP_COMMAND_DISCOVERY_POLL_INTERVAL,
        );
        sender.join().unwrap();
        assert_eq!(
            commands,
            vec![json!({"name": "late", "description": "Late command"})]
        );
        assert!(started.elapsed() < ACP_COMMAND_DISCOVERY_POLL_TIMEOUT);
    }

    #[test]
    fn acp_command_poll_persistent_empty_returns_empty() {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<Value>>();
        let sender = std::thread::spawn(move || {
            for _ in 0..4 {
                std::thread::sleep(std::time::Duration::from_millis(25));
                let _ = tx.send(Vec::new());
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        });
        let started = std::time::Instant::now();
        let commands = await_available_commands(
            Vec::new(),
            Some(&rx),
            std::time::Duration::from_millis(120),
            ACP_COMMAND_DISCOVERY_POLL_INTERVAL,
        );
        sender.join().unwrap();
        assert!(commands.is_empty());
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(100),
            "an empty command list must keep polling until the timeout"
        );
    }

    #[test]
    fn acp_command_poll_uses_initial_commands_without_waiting() {
        let (_tx, rx) = std::sync::mpsc::channel::<Vec<Value>>();
        let initial = vec![json!({"name": "compact", "description": "Compact"})];
        let started = std::time::Instant::now();
        let commands = await_available_commands(
            initial.clone(),
            Some(&rx),
            ACP_COMMAND_DISCOVERY_POLL_TIMEOUT,
            ACP_COMMAND_DISCOVERY_POLL_INTERVAL,
        );
        assert_eq!(commands, initial);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(100),
            "non-empty initial commands must not wait for the poll window"
        );
    }

    #[test]
    fn acp_command_discovery_timeout_only_applies_to_omp() {
        assert_eq!(
            acp_command_discovery_timeout("omp"),
            Some(std::time::Duration::from_millis(30_000))
        );
        assert_eq!(acp_command_discovery_timeout("devin"), None);
        assert_eq!(acp_command_discovery_timeout("droid"), None);
    }

    #[cfg(windows)]
    fn hanging_acp_script(marker: &std::path::Path) -> std::path::PathBuf {
        let script = marker.with_extension("cmd");
        let body = format!(
            "@echo off\r\nping -n 2 127.0.0.1 >nul\r\necho late>\"{}\"\r\n",
            marker.display()
        );
        std::fs::write(&script, body).unwrap();
        script
    }

    #[cfg(not(windows))]
    fn hanging_acp_script(marker: &std::path::Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = marker.with_extension("sh");
        let body = format!("#!/bin/sh\nsleep 1\necho late > '{}'\n", marker.display());
        std::fs::write(&script, body).unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        script
    }

    #[test]
    fn omp_acp_command_discovery_timeout_returns_upstream_error_and_kills_child() {
        let unique = crate::orchestration_engine::uuid_v4();
        let dir = std::env::temp_dir().join(format!("rune-omp-acp-timeout-{unique}"));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("late-marker.txt");
        let script = hanging_acp_script(&marker);
        let cwd = dir.to_string_lossy().to_string();
        let binary = script.to_string_lossy().to_string();
        let started = std::time::Instant::now();
        let error = discover_acp_commands_with_overrides_and_timeout(
            "omp",
            &cwd,
            None,
            None,
            Some(&binary),
            &[],
            Some(std::time::Duration::from_millis(150)),
        )
        .expect_err("hanging omp ACP child must time out");
        assert_eq!(
            error.0,
            "Timed out while discovering Omp commands over ACP."
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "timeout must not block on the hanging ACP child"
        );
        std::thread::sleep(std::time::Duration::from_millis(1500));
        assert!(
            !marker.exists(),
            "the timed-out OMP ACP child must be killed before it writes the marker"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cursor_editor_resolution_prefers_named_sibling() {
        let root = std::env::temp_dir().join(format!(
            "synara-cursor-resolution-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let editor = root.join("cursor.cmd");
        let sibling = root.join("cursor-agent.cmd");
        std::fs::write(&editor, "@echo off\n").unwrap();
        std::fs::write(&sibling, "@echo off\n").unwrap();
        let invocation = resolve_cursor_agent_invocation(Some(&editor.to_string_lossy()));
        assert_eq!(
            std::path::Path::new(&invocation.binary)
                .file_name()
                .and_then(|name| name.to_str()),
            Some("cursor-agent.cmd")
        );
        assert!(invocation.argument_prefix.is_empty());
        let _ = std::fs::remove_dir_all(&root);

        let custom = resolve_cursor_agent_invocation(Some("custom-cursor-cli"));
        assert_eq!(custom.binary, "custom-cursor-cli");
        assert!(custom.argument_prefix.is_empty());
    }

    #[test]
    fn acp_prompt_usage_normalizes_antigravity_token_fields() {
        let usage = acp_prompt_model_usage(
            &json!({
                "totalTokens": 54,
                "inputTokens": 42,
                "outputTokens": 3,
                "thoughtTokens": 9,
                "cachedReadTokens": 5,
                "cachedWriteTokens": 1,
            }),
            "gemini-3.8-pro-high",
        )
        .unwrap();
        let row = &usage["gemini-3.8-pro-high"];
        assert_eq!(row["totalTokens"], json!(54));
        assert_eq!(row["cacheReadInputTokens"], json!(5));
        assert_eq!(row["cacheCreationInputTokens"], json!(1));
        assert_eq!(row["thoughtTokens"], json!(9));
        assert!(acp_prompt_model_usage(&json!({"inputTokens": 1}), "model").is_none());
    }

    #[test]
    fn acp_cost_reads_only_finite_non_negative_usd_totals() {
        assert_eq!(
            read_acp_usd_cost(&json!({"cost": {"amount": 0.045, "currency": "USD"}})),
            Some(0.045)
        );
        assert_eq!(
            read_acp_usd_cost(&json!({"cost": {"amount": 0.0, "currency": "usd"}})),
            Some(0.0)
        );
        assert_eq!(
            read_acp_usd_cost(&json!({"cost": {"amount": 99, "currency": "EUR"}})),
            None
        );
        assert_eq!(
            read_acp_usd_cost(&json!({"cost": {"amount": -1, "currency": "USD"}})),
            None
        );
        assert_eq!(
            read_acp_usd_cost(&json!({"cost": {"amount": "x", "currency": "USD"}})),
            None
        );
        assert_eq!(read_acp_usd_cost(&json!({"cost": {"amount": 1}})), None);
        assert_eq!(read_acp_usd_cost(&json!({"cost": null})), None);
        assert_eq!(read_acp_usd_cost(&json!({"used": 20})), None);
    }

    #[test]
    fn usage_session_id_follows_upstream_provider_refs_rule() {
        assert_eq!(
            usage_session_id("cursor", Some("native-session"), Some("generation-1")),
            Some("native-session".to_string())
        );
        assert_eq!(
            usage_session_id("codex", Some("native-session"), Some("generation-1")),
            Some("native-session".to_string())
        );
        assert_eq!(
            usage_session_id("antigravity", Some("native-session"), Some("generation-1")),
            Some("native-session:generation-1".to_string())
        );
        assert_eq!(
            usage_session_id("devin", Some("native-session"), None),
            Some("native-session".to_string())
        );
        assert_eq!(
            usage_session_id("antigravity", Some("native-session"), Some("")),
            Some("native-session".to_string())
        );
        assert_eq!(usage_session_id("cursor", None, Some("generation-1")), None);
        assert_eq!(
            usage_session_id("devin", Some(""), Some("generation-1")),
            Some(":generation-1".to_string())
        );
    }

    #[cfg(windows)]
    #[test]
    fn environment_resolution_uses_child_path_without_parent_fallback() {
        let root = std::env::temp_dir().join(format!(
            "synara-env-resolution-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let child_bin = root.join("child-bin");
        std::fs::create_dir_all(&child_bin).unwrap();
        let cli = child_bin.join("droid.cmd");
        std::fs::write(&cli, "@echo off\r\n").unwrap();

        let environment = vec![
            ("PATH".to_string(), child_bin.to_string_lossy().into_owned()),
            ("PATHEXT".to_string(), ".COM;.EXE;.BAT;.CMD".to_string()),
        ];
        let resolved = resolve_executable_in_environment("droid", &environment, None).unwrap();
        assert!(resolved.to_string_lossy().eq_ignore_ascii_case(&cli.to_string_lossy()));
        assert!(resolve_executable_in_environment("droid.cmd", &environment, None).is_some());
        assert!(resolve_executable_in_environment("cmd", &environment, None).is_none());
        let extensionless = child_bin.join("extensionless");
        std::fs::write(&extensionless, "x").unwrap();
        assert!(resolve_executable_in_environment("extensionless", &environment, None).is_none());

        let fallback_home = root.join("home");
        let fallback_bin = fallback_home.join(".local/bin");
        std::fs::create_dir_all(&fallback_bin).unwrap();
        let fallback_cli = fallback_bin.join("droid.cmd");
        std::fs::write(&fallback_cli, "x").unwrap();
        let fallback_environment = vec![
            ("PATH".to_string(), String::new()),
            ("HOME".to_string(), fallback_home.to_string_lossy().into_owned()),
            ("USERPROFILE".to_string(), fallback_home.to_string_lossy().into_owned()),
            ("PATHEXT".to_string(), ".COM;.EXE;.BAT;.CMD".to_string()),
        ];
        let fallback = resolve_provider_executable_in_environment(
            "droid",
            &fallback_environment,
            None,
        )
        .unwrap();
        assert!(fallback
            .to_string_lossy()
            .eq_ignore_ascii_case(&fallback_cli.to_string_lossy()));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn devin_launch_key_excludes_live_switchable_model() {
        let first = acp_launch_key(
            "devin",
            Some("devin"),
            Some("fusion-lead-sidekick-a"),
            "full-access",
            "/tmp/work",
        );
        let second = acp_launch_key(
            "devin",
            Some("devin"),
            Some("fusion-lead-sidekick-b"),
            "full-access",
            "/tmp/work",
        );
        assert_eq!(first, second);
        let generic_first = acp_launch_key("acp", Some("acp"), Some("model-a"), "full-access", "/tmp/work");
        let generic_second = acp_launch_key("acp", Some("acp"), Some("model-b"), "full-access", "/tmp/work");
        assert_eq!(generic_first, generic_second);
        let omp_first = acp_launch_key("omp", Some("omp"), Some("model-a"), "full-access", "/tmp/work");
        let omp_second = acp_launch_key("omp", Some("omp"), Some("model-b"), "full-access", "/tmp/work");
        assert_ne!(omp_first, omp_second);
    }

    #[test]
    fn devin_supervised_modes_prefer_smart_and_fail_closed() {
        let modes = json!({
            "availableModes": [
                {"id": "bypass", "name": "Bypass"},
                {"id": "smart", "name": "Smart"},
                {"id": "accept-edits", "name": "Accept Edits"},
            ],
            "currentModeId": "bypass",
        });
        for runtime_mode in ["approval-required", "auto"] {
            assert_eq!(
                resolve_acp_mode("devin", &modes, runtime_mode, "", "native").unwrap(),
                Some("smart".to_string())
            );
        }

        let without_smart = json!({
            "availableModes": [
                {"id": "bypass", "name": "Bypass"},
                {"id": "accept-edits", "name": "Accept Edits"},
            ],
            "currentModeId": "bypass",
        });
        assert_eq!(
            resolve_acp_mode("devin", &without_smart, "auto", "", "native").unwrap(),
            Some("accept-edits".to_string())
        );

        let bypass_only = json!({
            "availableModes": [{"id": "bypass", "name": "Bypass"}],
            "currentModeId": "ask",
        });
        let err = resolve_acp_mode("devin", &bypass_only, "auto", "", "native").unwrap_err();
        assert!(err.contains("does not match any available ACP mode"));
    }

    #[test]
    fn local_auto_gate_modes_narrow_without_using_ask() {
        let modes = json!({
            "availableModes": [
                {"id": "bypass", "name": "Full Access"},
                {"id": "ask", "name": "Ask"},
                {"id": "smart", "name": "Smart"},
                {"id": "accept-edits", "name": "Accept Edits"},
            ],
            "currentModeId": "bypass",
        });
        for provider in ["devin", "omp", "cursor", "grok", "droid", "antigravity", "copilot", "acp"] {
            assert_eq!(
                resolve_acp_mode(provider, &modes, "auto", "", "local").unwrap(),
                Some("accept-edits".to_string())
            );
        }
        let without_accept = json!({
            "availableModes": [
                {"id": "bypass", "name": "Full Access"},
                {"id": "ask", "name": "Ask"},
                {"id": "smart", "name": "Smart"},
            ],
            "currentModeId": "bypass",
        });
        assert_eq!(
            resolve_acp_mode("devin", &without_accept, "auto", "", "local").unwrap(),
            Some("smart".to_string())
        );
    }

    #[test]
    fn non_devin_auto_runtime_mode_fails_closed() {
        let modes = json!({
            "availableModes": [{"id": "smart", "name": "Smart"}],
            "currentModeId": "ask",
        });
        let err = resolve_acp_mode("omp", &modes, "auto", "", "native").unwrap_err();
        assert_eq!(
            err,
            "Provider \"omp\" does not support Auto runtime mode. Auto is available only for Codex, Claude Code, Devin and Antigravity."
        );
    }

    #[test]
    fn antigravity_native_auto_prefers_agy_auto_and_degrades_to_default() {
        let modes = json!({
            "availableModes": [
                {"id": "default", "name": "Default"},
                {"id": "accept-edits", "name": "Accept edits"},
                {"id": "auto", "name": "Auto"},
                {"id": "plan", "name": "Plan"},
            ],
            "currentModeId": "default",
        });
        assert_eq!(
            resolve_acp_mode("antigravity", &modes, "auto", "", "native").unwrap(),
            Some("auto".to_string())
        );

        let enterprise_modes = json!({
            "availableModes": [
                {"id": "default", "name": "Default"},
                {"id": "accept-edits", "name": "Accept edits"},
                {"id": "plan", "name": "Plan"},
            ],
            "currentModeId": "accept-edits",
        });
        assert_eq!(
            resolve_acp_mode("antigravity", &enterprise_modes, "auto", "", "native").unwrap(),
            Some("default".to_string())
        );
    }

    #[test]
    fn antigravity_approval_required_never_widens_to_accept_edits() {
        let modes = json!({
            "availableModes": [
                {"id": "default", "name": "Default"},
                {"id": "accept-edits", "name": "Accept edits"},
                {"id": "auto", "name": "Auto"},
            ],
            "currentModeId": "auto",
        });
        assert_eq!(
            resolve_acp_mode("antigravity", &modes, "approval-required", "", "native").unwrap(),
            Some("default".to_string())
        );

        let without_default = json!({
            "availableModes": [
                {"id": "accept-edits", "name": "Accept edits"},
                {"id": "auto", "name": "Auto"},
            ],
            "currentModeId": "auto",
        });
        let err = resolve_acp_mode(
            "antigravity",
            &without_default,
            "approval-required",
            "",
            "native",
        )
        .unwrap_err();
        assert!(err.contains("does not match any available ACP mode"));
    }

    #[test]
    fn antigravity_full_access_uses_default_so_synara_auto_approves() {
        let modes = json!({
            "availableModes": [
                {"id": "default", "name": "Default"},
                {"id": "accept-edits", "name": "Accept edits"},
                {"id": "auto", "name": "Auto"},
            ],
            "currentModeId": "auto",
        });
        assert_eq!(
            resolve_acp_mode("antigravity", &modes, "full-access", "", "native").unwrap(),
            Some("default".to_string())
        );
    }

    #[test]
    fn droid_local_auto_uses_prompting_normal_mode() {
        assert_eq!(
            resolve_acp_mode("droid", &json!({"availableModes": [{"id":"accept-edits","name":"Accept Edits"}], "currentModeId":"accept-edits"}), "auto", "", "local").unwrap(),
            None
        );
        // Droid does not use the generic ACP mode names. Its provider-specific
        // setup intentionally selects `normal` for supervised Auto because
        // that is the mode that emits request_permission traffic for the gate.
    }

    #[test]
    fn cancelled_manual_permission_never_selects_allow() {
        let options = vec![json!({"optionId":"allow","kind":"allow_once"})];
        assert_eq!(
            permission_outcome(None, &options, true),
            json!({"outcome":"cancelled"})
        );
        assert_eq!(
            permission_outcome(None, &options, false),
            json!({"outcome":"selected","optionId":"allow"})
        );
    }

    #[test]
    fn acp_tool_update_preserves_order_and_adds_raw_output() {
        let mut tracked = json!({
            "toolCallId":"call-1",
            "status":"pending",
            "rawInput":{"command":"cargo test"},
            "_synaraOrder":1
        });
        merge_acp_tool_call_update(
            &mut tracked,
            &json!({"toolCallId":"call-1","status":"completed","rawOutput":"ok","content":null}),
        );
        assert_eq!(tracked["_synaraOrder"], json!(1));
        assert_eq!(tracked["status"], json!("completed"));
        assert_eq!(tracked["rawOutput"], json!("ok"));
        assert!(!tracked.as_object().unwrap().contains_key("content"));
    }

    #[test]
    fn compact_history_falls_back_when_raw_output_is_null() {
        let entry = compact_tool_history_entry(&json!({
            "title":"Run tests",
            "rawInput":{"command":"cargo test"},
            "rawOutput":null,
            "content":"test output"
        }));
        assert!(entry.contains("test output"));
        assert!(!entry.contains("null"));
    }

    #[test]
    fn compact_history_preserves_result_separately_from_long_args() {
        let entry = compact_tool_history_entry(&json!({
            "title":"Edit",
            "rawInput":{"patch":"x".repeat(700)},
            "rawOutput":"applied successfully"
        }));
        assert!(entry.ends_with("applied successfully\""));
    }

    #[test]
    fn full_history_leaves_current_result_after_long_args() {
        let entry = full_tool_history_entry(&json!({
            "title":"Edit",
            "rawInput":{"patch":"x".repeat(700)},
            "rawOutput":"applied successfully"
        }));
        assert!(entry.ends_with("applied successfully\""));
    }

    #[test]
    fn finish_turn_history_moves_bounded_entries_out_of_raw_map() {
        let ctx = ApprovalCtx {
            thread_id: "thread".into(),
            turn_id: "turn".into(),
            cancelled: Arc::new(AtomicBool::new(false)),
            runtime_mode: "full-access".into(),
            interaction_mode: "default".into(),
            provider: "devin".into(),
            user_request: "test".into(),
            tool_calls: Arc::new(Mutex::new(HashMap::new())),
            history: Arc::new(Mutex::new(Vec::new())),
            assistant_text: None,
        };
        ctx.tool_calls.lock().unwrap().insert(
            "call-1".into(),
            json!({"title":"Run","rawInput":{"command":"ls"},"rawOutput":"ok","_synaraOrder":1}),
        );
        finish_turn_history(&ctx);
        assert!(ctx.tool_calls.lock().unwrap().is_empty());
        assert!(ctx.history.lock().unwrap().is_empty());
    }

    #[test]
    fn acp_permission_kinds_map_to_projection_request_kinds() {
        assert_eq!(approval_request_kind("execute"), "command");
        assert_eq!(approval_request_kind("read"), "file-read");
        assert_eq!(approval_request_kind("edit"), "file-change");
        assert_eq!(approval_request_kind("delete"), "file-change");
        assert_eq!(approval_request_kind("other"), "tool");
        assert_eq!(approval_request_type("execute"), "exec_command_approval");
        assert_eq!(approval_request_type("read"), "file_read_approval");
        assert_eq!(approval_request_type("move"), "file_change_approval");
        assert_eq!(approval_request_type("other"), "tool_approval");
    }

    #[test]
    fn approval_summary_and_request_kind_match_upstream_projection() {
        assert_eq!(
            approval_requested_summary(Some("command")),
            "Command approval requested"
        );
        assert_eq!(
            approval_requested_summary(Some("file-read")),
            "File-read approval requested"
        );
        assert_eq!(
            approval_requested_summary(Some("file-change")),
            "File-change approval requested"
        );
        assert_eq!(
            approval_requested_summary(Some("permissions")),
            "Permission approval requested"
        );
        assert_eq!(
            approval_requested_summary(Some("tool")),
            "Tool approval requested"
        );
        assert_eq!(approval_requested_summary(None), "Approval requested");
        assert_eq!(
            approval_request_kind_from_type("command_execution_approval"),
            Some("command")
        );
        assert_eq!(
            approval_request_kind_from_type("exec_command_approval"),
            Some("command")
        );
        assert_eq!(
            approval_request_kind_from_type("file_read_approval"),
            Some("file-read")
        );
        assert_eq!(
            approval_request_kind_from_type("file_change_approval"),
            Some("file-change")
        );
        assert_eq!(
            approval_request_kind_from_type("apply_patch_approval"),
            Some("file-change")
        );
        assert_eq!(
            approval_request_kind_from_type("permissions_approval"),
            Some("permissions")
        );
        assert_eq!(
            approval_request_kind_from_type("tool_approval"),
            Some("tool")
        );
        assert_eq!(
            approval_request_kind_from_type("dynamic_tool_call"),
            Some("tool")
        );
        assert_eq!(approval_request_kind_from_type("unknown"), None);
    }

    #[test]
    fn approval_detail_truncation_matches_upstream_projection() {
        let exact = "x".repeat(2_000);
        assert_eq!(truncate_activity_detail(&exact), exact);
        let longer = "y".repeat(2_001);
        let truncated = truncate_activity_detail(&longer);
        assert_eq!(js_string_len(&truncated), 2_000);
        assert_eq!(truncated, format!("{}...", "y".repeat(1_997)));
    }

    #[test]
    fn approval_tool_presentation_matches_upstream_projection() {
        let claude = requested_mcp_tool_call_presentation(
            "tool_approval",
            &json!({
                "toolName": "mcp__synara__computer_launch_app",
                "input": {"app": "kcalc", "args": ["--hidpi"], "headless": false},
                "sessionApprovalAvailable": true,
                "toolUseId": "toolu_01"
            }),
        );
        assert_eq!(
            claude["toolName"],
            json!("mcp__synara__computer_launch_app")
        );
        let rows = claude["toolParamsDisplay"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        let value_of = |name: &str| {
            rows.iter()
                .find(|row| row["name"] == json!(name))
                .unwrap()["value"]
                .clone()
        };
        assert_eq!(value_of("app"), json!("kcalc"));
        assert_eq!(value_of("args"), json!("[\"--hidpi\"]"));
        assert_eq!(value_of("headless"), json!("false"));

        let empty = requested_mcp_tool_call_presentation(
            "tool_approval",
            &json!({"toolName": "Agent", "input": {}}),
        );
        assert_eq!(empty["toolName"], json!("Agent"));
        assert!(empty.get("toolParamsDisplay").is_none());

        let command = requested_mcp_tool_call_presentation(
            "command_execution_approval",
            &json!({"toolName": "Bash", "input": {"command": "ls"}}),
        );
        assert!(command.is_empty());

        let meta = requested_mcp_tool_call_presentation(
            "tool_approval",
            &json!({
                "_meta": {
                    "tool_name": "computer_launch_app",
                    "tool_title": "Open Calculator",
                    "tool_params_display": [
                        {"name": "app", "value": "kcalc", "display_name": "app"}
                    ]
                }
            }),
        );
        assert_eq!(meta["title"], json!("Open Calculator"));
        assert_eq!(meta["toolName"], json!("computer_launch_app"));
        assert_eq!(
            meta["toolParamsDisplay"],
            json!([{"display_name": "app", "name": "app", "value": "kcalc"}])
        );
    }

    #[test]
    fn approval_tool_presentation_redacts_credentials_before_persistence() {
        let claude = requested_mcp_tool_call_presentation(
            "tool_approval",
            &json!({
                "toolName": "mcp__github__create_issue",
                "input": {
                    "repo": "synara",
                    "token": "ghp_live_secret",
                    "headers": {"Authorization": "Bearer live-secret", "Accept": "application/json"},
                    "max_tokens": 5
                }
            }),
        );
        let rows = claude["toolParamsDisplay"].as_array().unwrap();
        let value_of = |name: &str| {
            rows.iter()
                .find(|row| row["name"] == json!(name))
                .unwrap()["value"]
                .clone()
        };
        assert_eq!(value_of("repo"), json!("synara"));
        assert_eq!(value_of("token"), json!("[redacted]"));
        let headers: Value =
            serde_json::from_str(value_of("headers").as_str().unwrap()).unwrap();
        assert_eq!(headers["Authorization"], json!("[redacted]"));
        assert_eq!(headers["Accept"], json!("application/json"));
        assert_eq!(value_of("max_tokens"), json!("5"));

        let codex = requested_mcp_tool_call_presentation(
            "tool_approval",
            &json!({
                "_meta": {
                    "tool_name": "deploy",
                    "tool_params_display": [
                        {"name": "api_key", "value": "sk-live-secret"},
                        {"name": "target", "value": "staging", "display_name": "Target"},
                        {"name": "options", "value": {"clientSecret": "live-secret", "dryRun": true}},
                        {"name": "headers", "value": "{\"Authorization\":\"Bearer live-secret\",\"Accept\":\"application/json\"}"},
                        {"name": "config", "value": "{ \"dryRun\": true }"}
                    ]
                }
            }),
        );
        let rows = codex["toolParamsDisplay"].as_array().unwrap();
        let row = |name: &str| -> Value {
            rows.iter()
                .find(|row| row["name"] == json!(name))
                .cloned()
                .unwrap()
        };
        assert_eq!(row("api_key")["value"], json!("[redacted]"));
        assert_eq!(row("target")["display_name"], json!("Target"));
        let options: Value =
            serde_json::from_str(row("options")["value"].as_str().unwrap()).unwrap();
        assert_eq!(options["clientSecret"], json!("[redacted]"));
        assert_eq!(options["dryRun"], json!(true));
        assert_eq!(row("config")["value"], json!("{ \"dryRun\": true }"));
        assert!(!serde_json::to_string(&codex).unwrap().contains("live-secret"));
        assert!(!serde_json::to_string(&claude).unwrap().contains("ghp_live_secret"));
    }

    #[test]
    fn sparse_permission_request_keeps_tracked_execute_kind() {
        let mut request = json!({"toolCallId": "call-1", "kind": "unknown", "title": "Tool"});
        let tracked = json!({
            "toolCallId": "call-1",
            "kind": "execute",
            "title": "Run tests",
            "rawInput": {"command": "cargo test"},
        });
        merge_tracked_tool_call(&mut request, &tracked);
        assert_eq!(request.get("kind").and_then(Value::as_str), Some("execute"));
        assert_eq!(
            request.get("title").and_then(Value::as_str),
            Some("Run tests")
        );
        assert_eq!(
            request.pointer("/rawInput/command").and_then(Value::as_str),
            Some("cargo test")
        );
    }

    #[test]
    fn acp_provider_profiles_cover_shared_stdio_providers() {
        for provider in ["devin", "omp", "cursor", "grok", "droid", "antigravity"] {
            assert!(supports_provider(provider));
            assert!(acp_launch_profile(provider, "full-access", None).is_some());
        }
        assert!(!supports_provider("opencode"));
        assert!(!supports_provider("codex"));
        assert!(acp_launch_profile("opencode", "full-access", None).is_none());
    }

    #[test]
    fn acp_provider_profiles_use_provider_native_commands() {
        let cloud =
            acp_launch_profile("devinCloud", "full-access", Some("account-default")).unwrap();
        assert_eq!(cloud.args, vec!["acp", "--cloud"]);
        assert_eq!(
            selected_acp_model("devinCloud", &json!({"model":"swe-2"})),
            None
        );
        let devin = acp_launch_profile("devin", "full-access", Some("devin-1")).unwrap();
        assert_eq!(devin.args, vec!["acp", "--model", "devin-1"]);

        let omp = acp_launch_profile("omp", "full-access", Some("gpt-5")).unwrap();
        assert_eq!(omp.args, vec!["acp"]);

        let cursor = acp_launch_profile("cursor", "full-access", None).unwrap();
        assert_eq!(cursor.args, vec!["acp"]);
        assert!(cursor.env.contains(&("NO_BROWSER", "true")));

        let grok = acp_launch_profile("grok", "full-access", Some("grok-code-fast-1")).unwrap();
        assert_eq!(
            grok.args,
            vec![
                "--permission-mode",
                "default",
                "agent",
                "--no-leader",
                "--always-approve",
                "-m",
                "grok-code-fast-1",
                "stdio"
            ]
        );

        let droid = acp_launch_profile("droid", "full-access", Some("droid-core")).unwrap();
        assert_eq!(
            droid.args,
            vec!["exec", "--output-format", "acp", "-m", "droid-core"]
        );

        let antigravity = acp_launch_profile("antigravity", "approval-required", None).unwrap();
        assert_eq!(antigravity.args, vec!["acp"]);

        let antigravity_auto = acp_launch_profile("antigravity", "auto", None).unwrap();
        assert!(antigravity_auto.args.iter().any(|arg| arg == "--sandbox"));
        assert!(
            !antigravity_auto
                .args
                .iter()
                .any(|arg| arg == "--dangerously-skip-permissions")
        );

        let antigravity_full = acp_launch_profile("antigravity", "full-access", None).unwrap();
        assert!(
            antigravity_full
                .args
                .iter()
                .any(|arg| arg == "--dangerously-skip-permissions")
        );
        assert!(!antigravity_full.args.iter().any(|arg| arg == "--sandbox"));
    }

    #[test]
    fn auth_method_selection_prefers_provider_cached_methods() {
        let methods = vec![
            json!({"id": "browser-oauth"}),
            json!({"id": "cached_token"}),
        ];
        assert_eq!(
            select_auth_method("devin", &methods),
            Some("cached_token".to_string())
        );
        // Unknown providers fall back to the first advertised method.
        assert_eq!(
            select_auth_method("omp", &methods),
            Some("browser-oauth".to_string())
        );
        assert_eq!(select_auth_method("omp", &[]), None);
    }

    #[test]
    fn auth_required_errors_are_detected() {
        assert!(is_auth_required_error(&err(
            "acp session/new error: authentication required"
        )));
        assert!(is_auth_required_error(&err("unauthorized")));
        assert!(!is_auth_required_error(&err(
            "timeout waiting for response"
        )));
    }

    #[test]
    fn provider_specializations_add_reasoning_and_dirs() {
        let grok = acp_launch_profile_ex("grok", "full-access", None, Some("high"), &[]).unwrap();
        assert!(
            grok.args
                .windows(2)
                .any(|w| w == ["--reasoning-effort", "high"])
        );

        let droid =
            acp_launch_profile_ex("droid", "full-access", None, Some("medium"), &[]).unwrap();
        assert!(droid.args.windows(2).any(|w| w == ["-r", "medium"]));

        let agy = acp_launch_profile_ex(
            "antigravity",
            "full-access",
            None,
            None,
            &["/extra/dir".to_string()],
        )
        .unwrap();
        assert!(
            agy.args
                .windows(2)
                .any(|w| w == ["--add-dir", "/extra/dir"])
        );
    }

    #[test]
    fn devin_mid_turn_capability_requires_exact_boolean_meta() {
        assert!(devin_supports_mid_turn_prompts(&json!({
            "agentCapabilities": {"_meta": {"cognition.ai/midTurnPrompts": true}}
        })));
        assert!(!devin_supports_mid_turn_prompts(&json!({
            "agentCapabilities": {"_meta": {"cognition.ai/midTurnPrompts": "true"}}
        })));
        assert!(!devin_supports_mid_turn_prompts(
            &json!({"agentCapabilities": {}})
        ));
    }

    #[test]
    fn devin_plan_meta_accepts_only_absolute_plan_markdown_paths() {
        let valid =
            json!({"_meta":{"cognition.ai/planFilePath":"/home/u/.devin/plans/plan-test.md"}});
        assert_eq!(
            devin_plan_file_path_from_session_meta(&valid).as_deref(),
            Some("/home/u/.devin/plans/plan-test.md")
        );
        for path in [
            "plan-test.md",
            "/tmp/other.md",
            "/home/u/.devin/plans/plan-test.txt",
        ] {
            let meta = json!({"_meta":{"cognition.ai/planFilePath":path}});
            assert_eq!(
                devin_plan_file_path_from_session_meta(&meta),
                None,
                "{path}"
            );
        }
    }

    #[test]
    fn proposed_plan_tag_extraction_trims_the_single_block() {
        assert_eq!(
            extract_proposed_plan_markdown(
                "intro\n<proposed_plan>\n# Plan\nsteps\n</proposed_plan>\noutro"
            ),
            Some("# Plan\nsteps".to_string())
        );
        assert_eq!(extract_proposed_plan_markdown("# Plan without tags"), None);
    }

    #[test]
    fn devin_model_selection_resolves_discovered_runtime_variants() {
        let script = if cfg!(windows) {
            std::env::temp_dir().join(format!("synara-devin-models-test-{}.cmd", std::process::id()))
        } else {
            std::env::temp_dir().join(format!("synara-devin-models-test-{}", std::process::id()))
        };
        #[cfg(windows)]
        std::fs::write(
            &script,
            "@echo off\r\necho {\"models\":[{\"family_uid\":\"swe-2\",\"variants\":[{\"model_uid\":\"swe-2-medium\",\"label\":\"Medium\"},{\"model_uid\":\"swe-2-high\",\"label\":\"High\"},{\"model_uid\":\"swe-2-lightning\",\"label\":\"Lightning\"}]},{\"family_uid\":\"swe-2-1\",\"variants\":[{\"model_uid\":\"swe-2-1-max\",\"label\":\"Max\"}]}]}\r\n",
        )
        .unwrap();
        #[cfg(not(windows))]
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s' '{\"models\":[{\"family_uid\":\"swe-2\",\"variants\":[{\"model_uid\":\"swe-2-medium\",\"label\":\"Medium\"},{\"model_uid\":\"swe-2-high\",\"label\":\"High\"},{\"model_uid\":\"swe-2-lightning\",\"label\":\"Lightning\"}]},{\"family_uid\":\"swe-2-1\",\"variants\":[{\"model_uid\":\"swe-2-1-max\",\"label\":\"Max\"}]}]}'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        unsafe {
            std::env::set_var("SYNARA_DEVIN_CLI", &script);
        }
        let selection = json!({"model":"swe-2","options":{"reasoningEffort":"high"}});
        assert_eq!(
            resolve_devin_selected_model(&selection),
            Some("swe-2-high".to_string())
        );
        let selection = json!({"model":"swe-2","options":{"fastMode":true}});
        assert_eq!(
            resolve_devin_selected_model(&selection),
            Some("swe-2-lightning".to_string())
        );
        let selection = json!({"model":"swe-2-1","options":{"reasoningEffort":"max"}});
        assert_eq!(
            resolve_devin_selected_model(&selection),
            Some("swe-2-1-max".to_string())
        );
        unsafe {
            std::env::remove_var("SYNARA_DEVIN_CLI");
        }
        let _ = std::fs::remove_file(script);
    }

    #[test]
    fn unknown_swe_models_fall_back_to_swe21_max() {
        // Retired generations and unknown swe-family selections must not reach
        // the CLI: they fall back to SWE 2.1 Max. Non-swe direct model_uids
        // pass through untouched.
        let legacy = json!({"model":"swe-1-7","options":{"fastMode":true}});
        assert_eq!(
            resolve_devin_selected_model(&legacy),
            Some("swe-2-1-max".to_string())
        );
        let unknown = json!({"model":"swe-3-9"});
        assert_eq!(
            resolve_devin_selected_model(&unknown),
            Some("swe-2-1-max".to_string())
        );
        let direct = json!({"model":"claude-opus-5-5-max"});
        assert_eq!(
            resolve_devin_selected_model(&direct),
            Some("claude-opus-5-5-max".to_string())
        );
    }

    #[test]
    fn devin_credentials_toml_reads_supported_keys() {
        let parsed = parse_devin_credentials_toml(
            "windsurf_api_key = \"secret-example\"\napi_server_url = 'https://api.example.test' # comment\n",
        );
        assert_eq!(parsed.api_key.as_deref(), Some("secret-example"));
        assert_eq!(
            parsed.api_server_url.as_deref(),
            Some("https://api.example.test")
        );
    }

    #[test]
    fn devin_api_server_url_validation_allows_https_and_loopback_only() {
        assert_eq!(
            validate_devin_api_server_url(Some("https://example.test/api/?x=1#frag".into())).unwrap(),
            Some("https://example.test/api".to_string())
        );
        assert!(validate_devin_api_server_url(Some("http://127.0.0.1:3000".into()))
            .unwrap()
            .is_some());
        assert!(validate_devin_api_server_url(Some("http://example.test".into())).is_err());
        assert!(validate_devin_api_server_url(Some("https://user:pass@example.test".into())).is_err());
    }

    #[test]
    fn devin_fast_context_title_is_prefixed() {
        let mut update = json!({
            "sessionUpdate": "tool_call",
            "title": "Searched for AuthStore",
            "_meta": {"cognition.ai/inferenceToolName": "find_code_context"}
        });
        normalize_devin_fast_context_update("devin", &mut update);
        assert_eq!(update["title"], "Fast Context: Searched for AuthStore");
        normalize_devin_fast_context_update("devin", &mut update);
        assert_eq!(update["title"], "Fast Context: Searched for AuthStore");
    }

    #[test]
    fn devin_full_access_still_maps_to_bypass() {
        let modes = json!({
            "availableModes": [{"id": "bypass", "name": "Bypass"}],
            "currentModeId": "code",
        });
        assert_eq!(
            resolve_acp_mode("devin", &modes, "full-access", "", "native").unwrap(),
            Some("bypass".to_string())
        );
    }
    #[cfg(windows)]
    #[test]
    fn windows_cmd_shim_runs_through_cmd() {
        let dir = std::env::temp_dir().join(format!("synara-cmd-shim-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let shim = dir.join("provider.cmd");
        std::fs::write(&shim, "@echo off\r\necho args:%~1\r\n").unwrap();
        let output = provider_process_command(&shim.to_string_lossy())
            .arg("hello world")
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("args:hello world"));
    }

    #[test]
    fn executable_file_requires_unix_execute_bit() {
        let path = std::env::temp_dir().join(format!("synara-acp-bin-test-{}", std::process::id()));
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(!super::is_executable_file(&path));
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(super::is_executable_file(&path));
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn implementation_marks_only_the_source_plan_once() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_threads(thread_id, latest_turn_id, has_actionable_proposed_plan);
             CREATE TABLE projection_thread_proposed_plans(thread_id, plan_id, turn_id,
                 implemented_at, implementation_thread_id, updated_at);
             INSERT INTO projection_threads VALUES('source','b',1);
             INSERT INTO projection_thread_proposed_plans VALUES
                 ('source','one','a',NULL,NULL,'1'), ('source','two','b',NULL,NULL,'2');",
        ).unwrap();
        super::mark_plan_started(&conn, "source", "one", "target", "3").unwrap();
        let actionable = || conn.query_row(
            "SELECT has_actionable_proposed_plan FROM projection_threads", [], |r| r.get::<_,bool>(0),
        ).unwrap();
        assert!(actionable());
        super::mark_plan_started(&conn, "source", "two", "target", "4").unwrap();
        super::mark_plan_started(&conn, "source", "two", "other", "5").unwrap();
        assert!(!actionable());
        let target: String = conn.query_row(
            "SELECT implementation_thread_id FROM projection_thread_proposed_plans WHERE plan_id='two'",
            [], |r| r.get(0),
        ).unwrap();
        assert_eq!(target, "target");
    }

    #[test]
    fn adopt_or_insert_turn_adopts_pending_start() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_turns (
                thread_id TEXT NOT NULL,
                turn_id TEXT,
                pending_message_id TEXT,
                source_proposed_plan_thread_id TEXT,
                source_proposed_plan_id TEXT,
                assistant_message_id TEXT,
                state TEXT,
                requested_at TEXT,
                started_at TEXT,
                completed_at TEXT,
                started_without_git_workspace INTEGER DEFAULT 0,
                checkpoint_turn_count INTEGER,
                checkpoint_ref TEXT,
                checkpoint_status TEXT,
                checkpoint_files_json TEXT,
                PRIMARY KEY (thread_id, turn_id)
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_turns (
                thread_id, turn_id, pending_message_id, state, requested_at, checkpoint_files_json
             ) VALUES ('thread', NULL, 'message', 'pending', '2026-01-01T00:00:00.000Z', '[]')",
            [],
        )
        .unwrap();

        adopt_or_insert_turn(
            &conn,
            "thread",
            "turn",
            "message",
            "assistant",
            "2026-01-01T00:00:01.000Z",
        )
        .unwrap();

        let row: (String, String, String, String, Option<String>) = conn
            .query_row(
                "SELECT turn_id, pending_message_id, state, requested_at, started_at \
                 FROM projection_turns WHERE thread_id = 'thread'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(row.0, "turn");
        assert_eq!(row.1, "message");
        assert_eq!(row.2, "running");
        assert_eq!(row.3, "2026-01-01T00:00:00.000Z");
        assert_eq!(row.4.as_deref(), Some("2026-01-01T00:00:01.000Z"));
    }

    #[test]
    fn provider_events_invalidate_shell_only_for_shell_visible_projection_changes() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE orchestration_events (
                event_id TEXT,
                aggregate_kind TEXT,
                stream_id TEXT,
                stream_version INTEGER,
                event_type TEXT,
                occurred_at TEXT,
                command_id TEXT,
                causation_event_id TEXT,
                correlation_id TEXT,
                actor_kind TEXT,
                payload_json TEXT,
                metadata_json TEXT
            );
            CREATE TABLE projection_state (
                projector TEXT PRIMARY KEY,
                last_applied_sequence INTEGER NOT NULL,
                updated_at TEXT NOT NULL
            );",
        )
        .unwrap();

        append_event(
            &conn,
            "thread",
            "thread.token-usage.updated",
            "2026-01-01T00:00:00.000Z",
            json!({"threadId":"thread"}),
        )
        .unwrap();
        append_event(
            &conn,
            "thread",
            "thread.message-sent",
            "2026-01-01T00:00:01.000Z",
            json!({"threadId":"thread","streaming":true}),
        )
        .unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM projection_state", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0, "detail-only events must not rebuild the shell snapshot");

        append_event(
            &conn,
            "thread",
            "thread.message-sent",
            "2026-01-01T00:00:02.000Z",
            json!({"threadId":"thread","streaming":false}),
        )
        .unwrap();
        let event_rowid: i64 = conn
            .query_row("SELECT MAX(rowid) FROM orchestration_events", [], |row| row.get(0))
            .unwrap();
        for projector in crate::orchestration_snapshot::REQUIRED_SNAPSHOT_PROJECTORS {
            let invalidation: i64 = conn
                .query_row(
                    "SELECT last_applied_sequence FROM projection_state WHERE projector = ?1",
                    params![*projector],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(invalidation, event_rowid);
        }

        append_event(
            &conn,
            "thread",
            "thread.session-set",
            "2026-01-01T00:00:03.000Z",
            json!({"threadId":"thread","session":{"status":"ready"}}),
        )
        .unwrap();
        let event_rowid: i64 = conn
            .query_row("SELECT MAX(rowid) FROM orchestration_events", [], |row| row.get(0))
            .unwrap();
        for projector in crate::orchestration_snapshot::REQUIRED_SNAPSHOT_PROJECTORS {
            let invalidation: i64 = conn
                .query_row(
                    "SELECT last_applied_sequence FROM projection_state WHERE projector = ?1",
                    params![*projector],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(invalidation, event_rowid);
        }
    }

    fn assistant_completion_test_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE orchestration_events (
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
            );
            CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                workspace_root TEXT NOT NULL
            );
            CREATE TABLE projection_threads (
                thread_id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL,
                env_mode TEXT,
                worktree_path TEXT,
                working_directory TEXT
            );
            CREATE TABLE message_text_segments (
                thread_id TEXT, message_id TEXT, sequence INTEGER, started_at TEXT,
                ended_at TEXT, text TEXT, PRIMARY KEY(thread_id, message_id, sequence)
            );
            CREATE TABLE projection_thread_messages (
                message_id TEXT NOT NULL,
                thread_id TEXT NOT NULL,
                turn_id TEXT,
                role TEXT NOT NULL,
                text TEXT NOT NULL,
                is_streaming INTEGER NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                attachments_json TEXT,
                source TEXT NOT NULL DEFAULT 'native',
                starts_new_turn INTEGER NOT NULL DEFAULT 0,
                async_user_input_json TEXT,
                PRIMARY KEY (thread_id, message_id)
            );
            CREATE TABLE projection_thread_activities (
                activity_id TEXT PRIMARY KEY,
                thread_id TEXT NOT NULL,
                turn_id TEXT,
                tone TEXT NOT NULL,
                kind TEXT NOT NULL,
                summary TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                created_at TEXT NOT NULL,
                sequence INTEGER
            );",
        )
        .unwrap();
        crate::attachments_http::ensure_managed_schema(&conn);
        conn
    }

    #[test]
    fn assistant_completion_stages_claims_and_attaches_inline_images() {
        let root = std::env::temp_dir().join(format!(
            "synara-assistant-completion-{}-{}",
            std::process::id(),
            crate::orchestration_engine::uuid_v4()
        ));
        let cwd = root.join("project");
        let attachments_dir = root.join("attachments");
        std::fs::create_dir_all(&cwd).unwrap();
        let bytes = b"\x89PNG\r\n\x1a\nfake-png-bytes";
        std::fs::write(cwd.join("shot.png"), bytes).unwrap();
        let conn = assistant_completion_test_conn();
        let now = "2026-01-01T00:00:00.000Z";
        conn.execute(
            "INSERT INTO projection_projects (project_id, kind, workspace_root) \
             VALUES ('proj', 'project', ?1)",
            params![cwd.to_string_lossy()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_threads \
             (thread_id, project_id, env_mode, worktree_path, working_directory) \
             VALUES ('thread', 'proj', 'local', NULL, ?1)",
            params![cwd.to_string_lossy()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_thread_messages \
             (message_id, thread_id, turn_id, role, text, is_streaming, created_at, updated_at, \
              attachments_json, source, starts_new_turn) \
             VALUES ('msg', 'thread', 'turn', 'assistant', \
                     'Here it is\n\n![shot](./shot.png)', 1, ?1, ?1, '[]', 'native', 0)",
            params![now],
        )
        .unwrap();

        complete_assistant_message(&conn, "thread", "msg", "turn", "", &attachments_dir).unwrap();

        let command_id = crate::provider_attachments::assistant_completion_command_id(
            "thread", "turn", "msg",
        );
        let expected_id = crate::provider_attachments::assistant_image_attachment_id(
            "thread",
            "msg",
            "./shot.png",
            &command_id,
        );
        let blob: (String, String, String, String, i64, Option<String>) = conn
            .query_row(
                "SELECT state, claim_command_id, claim_message_id, kind, size_bytes, staging_expires_at \
                 FROM managed_attachment_blobs WHERE attachment_id = ?1",
                params![expected_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(blob.0, "claimed");
        assert_eq!(blob.1, command_id);
        assert_eq!(blob.2, "msg");
        assert_eq!(blob.3, "image");
        assert_eq!(blob.4, bytes.len() as i64);
        assert_eq!(blob.5, None);
        let relative_path: String = conn
            .query_row(
                "SELECT relative_path FROM managed_attachment_blobs WHERE attachment_id = ?1",
                params![expected_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(attachments_dir.join(&relative_path).is_file());

        let (streaming, attachments_json): (i64, Option<String>) = conn
            .query_row(
                "SELECT is_streaming, attachments_json FROM projection_thread_messages \
                 WHERE thread_id = 'thread' AND message_id = 'msg'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(streaming, 0);
        let attachments: Value =
            serde_json::from_str(attachments_json.as_deref().unwrap()).unwrap();
        let items = attachments.as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["id"], expected_id);
        assert_eq!(items[0]["sourcePath"], "./shot.png");
        assert_eq!(items[0]["type"], "image");

        let (event_command_id, payload_json): (Option<String>, String) = conn
            .query_row(
                "SELECT command_id, payload_json FROM orchestration_events \
                 WHERE event_type = 'thread.message-sent' ORDER BY sequence DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(event_command_id.as_deref(), Some(command_id.as_str()));
        let payload: Value = serde_json::from_str(&payload_json).unwrap();
        assert_eq!(payload["messageId"], "msg");
        assert_eq!(payload["streaming"], false);
        assert_eq!(payload["attachments"][0]["id"], expected_id);

        let (status, result_sequence): (String, i64) = conn
            .query_row(
                "SELECT status, result_sequence FROM orchestration_command_receipts \
                 WHERE command_id = ?1",
                params![command_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "accepted");
        let event_sequence: i64 = conn
            .query_row(
                "SELECT MAX(sequence) FROM orchestration_events",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(result_sequence, event_sequence);

        std::fs::remove_file(cwd.join("shot.png")).unwrap();
        let events_before: i64 = conn
            .query_row("SELECT COUNT(*) FROM orchestration_events", [], |row| row.get(0))
            .unwrap();
        complete_assistant_message(&conn, "thread", "msg", "turn", "", &attachments_dir).unwrap();
        let events_after: i64 = conn
            .query_row("SELECT COUNT(*) FROM orchestration_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(events_after, events_before, "replay must not emit a second event");
        let still_attached: String = conn
            .query_row(
                "SELECT attachments_json FROM projection_thread_messages \
                 WHERE thread_id = 'thread' AND message_id = 'msg'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(still_attached.contains(&expected_id));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn assistant_completion_preserves_answer_when_image_snapshot_is_unavailable() {
        let root = std::env::temp_dir().join(format!(
            "synara-assistant-completion-missing-{}-{}",
            std::process::id(),
            crate::orchestration_engine::uuid_v4()
        ));
        let cwd = root.join("project");
        let attachments_dir = root.join("attachments");
        std::fs::create_dir_all(&cwd).unwrap();
        let conn = assistant_completion_test_conn();
        conn.execute(
            "INSERT INTO projection_projects (project_id, kind, workspace_root) \
             VALUES ('proj', 'project', ?1)",
            params![cwd.to_string_lossy()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_threads \
             (thread_id, project_id, env_mode, worktree_path, working_directory) \
             VALUES ('thread', 'proj', 'local', NULL, ?1)",
            params![cwd.to_string_lossy()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_thread_messages \
             (message_id, thread_id, turn_id, role, text, is_streaming, created_at, updated_at, \
              attachments_json, source, starts_new_turn) \
             VALUES ('msg', 'thread', 'turn', 'assistant', \
                     'answer ![missing](./missing.png)', 1, 'now', 'now', '[]', 'native', 0)",
            [],
        )
        .unwrap();

        complete_assistant_message(&conn, "thread", "msg", "turn", "", &attachments_dir).unwrap();
        let (streaming, text, attachments_json): (i64, String, Option<String>) = conn
            .query_row(
                "SELECT is_streaming, text, attachments_json FROM projection_thread_messages \
                 WHERE thread_id = 'thread' AND message_id = 'msg'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(streaming, 0);
        assert_eq!(text, "answer ![missing](./missing.png)");
        assert_eq!(attachments_json.as_deref(), Some("[]"));
        let blobs: i64 = conn
            .query_row("SELECT COUNT(*) FROM managed_attachment_blobs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(blobs, 0);
        let payload_json: String = conn
            .query_row(
                "SELECT payload_json FROM orchestration_events WHERE event_type = 'thread.message-sent'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let payload: Value = serde_json::from_str(&payload_json).unwrap();
        assert!(payload.get("attachments").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn message_sent_payloads(conn: &Connection) -> Vec<Value> {
        let mut statement = conn
            .prepare(
                "SELECT payload_json FROM orchestration_events \
                 WHERE event_type = 'thread.message-sent' ORDER BY sequence",
            )
            .unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|raw| serde_json::from_str::<Value>(&raw.unwrap()).unwrap())
            .collect()
    }

    fn message_row(conn: &Connection, message_id: &str) -> Option<(String, i64, Option<String>)> {
        conn.query_row(
            "SELECT text, is_streaming, async_user_input_json \
             FROM projection_thread_messages \
             WHERE thread_id = 'thread' AND message_id = ?1",
            params![message_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .unwrap()
    }

    #[test]
    fn finalize_assistant_message_skips_empty_and_whitespace_without_async_questions() {
        let conn = assistant_completion_test_conn();
        let attachments_dir = std::env::temp_dir();
        let empty = FinalizeAssistantMessageInput {
            thread_id: "thread",
            message_id: "msg",
            turn_id: "turn",
            buffered_text: "",
            fallback_text: None,
            async_questions: None,
            segments: &[],
            segments_spilled: false,
            attachments_dir: &attachments_dir,
        };
        assert!(!finalize_assistant_message(&conn, &empty).unwrap());
        assert!(message_row(&conn, "msg").is_none());
        assert!(message_sent_payloads(&conn).is_empty());

        // A whitespace-only buffer still wins over fallback text, and is not
        // renderable, so the message is skipped without creating an empty row.
        let whitespace = FinalizeAssistantMessageInput {
            buffered_text: "   \n",
            fallback_text: Some("should not be used"),
            ..empty
        };
        assert!(!finalize_assistant_message(&conn, &whitespace).unwrap());
        assert!(message_row(&conn, "msg").is_none());
        assert!(message_sent_payloads(&conn).is_empty());

        let whitespace_fallback = FinalizeAssistantMessageInput {
            buffered_text: "",
            fallback_text: Some(" \t"),
            ..empty
        };
        assert!(!finalize_assistant_message(&conn, &whitespace_fallback).unwrap());
        assert!(message_row(&conn, "msg").is_none());
        assert!(message_sent_payloads(&conn).is_empty());
    }

    #[test]
    fn finalize_assistant_message_prefers_buffer_then_fallback_text() {
        let conn = assistant_completion_test_conn();
        let attachments_dir = std::env::temp_dir();

        let fallback = FinalizeAssistantMessageInput {
            thread_id: "thread",
            message_id: "fallback-msg",
            turn_id: "turn",
            buffered_text: "",
            fallback_text: Some("Fallback answer"),
            async_questions: None,
            segments: &[],
            segments_spilled: false,
            attachments_dir: &attachments_dir,
        };
        assert!(finalize_assistant_message(&conn, &fallback).unwrap());
        let payloads = message_sent_payloads(&conn);
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0]["text"], "Fallback answer");
        assert_eq!(payloads[0]["streaming"], true);
        assert!(payloads[0].get("segmentStartedAt").is_none());
        assert_eq!(payloads[1]["text"], "Fallback answer");
        assert_eq!(payloads[1]["streaming"], false);
        assert_eq!(
            message_row(&conn, "fallback-msg").unwrap(),
            ("Fallback answer".to_string(), 0, None)
        );

        let buffered_conn = assistant_completion_test_conn();
        let buffered = FinalizeAssistantMessageInput {
            message_id: "buffered-msg",
            buffered_text: "Buffered answer",
            fallback_text: Some("Ignored fallback"),
            ..fallback
        };
        assert!(finalize_assistant_message(&buffered_conn, &buffered).unwrap());
        let payloads = message_sent_payloads(&buffered_conn);
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0]["text"], "Buffered answer");
        assert_eq!(payloads[1]["text"], "Buffered answer");
    }

    #[test]
    fn finalize_assistant_message_fans_out_segments_and_collapses_spilled_buffers() {
        let conn = assistant_completion_test_conn();
        let attachments_dir = std::env::temp_dir();
        let segments = vec![
            AssistantTextSegment {
                text: "Plan: ".into(),
                started_at: Some("2026-01-01T00:00:00.000Z".into()),
                sequence: Some(11),
            },
            AssistantTextSegment {
                text: "scan files.".into(),
                started_at: Some("2026-01-01T00:00:01.000Z".into()),
                sequence: Some(12),
            },
            AssistantTextSegment {
                text: "Done.".into(),
                started_at: Some("2026-01-01T00:00:02.000Z".into()),
                sequence: Some(13),
            },
        ];
        let input = FinalizeAssistantMessageInput {
            thread_id: "thread",
            message_id: "segmented",
            turn_id: "turn",
            buffered_text: "Plan: scan files.Done.",
            fallback_text: None,
            async_questions: None,
            segments: &segments,
            segments_spilled: false,
            attachments_dir: &attachments_dir,
        };
        assert!(finalize_assistant_message(&conn, &input).unwrap());
        let payloads = message_sent_payloads(&conn);
        assert_eq!(payloads.len(), 4);
        for (index, expected) in segments.iter().enumerate() {
            assert_eq!(payloads[index]["text"], expected.text);
            assert_eq!(payloads[index]["streaming"], true);
            assert_eq!(
                payloads[index]["segmentStartedAt"],
                expected.started_at.clone().unwrap()
            );
            assert_eq!(payloads[index]["segmentSequence"], expected.sequence.unwrap());
        }
        assert_eq!(payloads[3]["text"], "Plan: scan files.Done.");
        assert_eq!(payloads[3]["streaming"], false);
        assert_eq!(
            message_row(&conn, "segmented").unwrap(),
            ("Plan: scan files.Done.".to_string(), 0, None)
        );

        // A spilled buffer cannot reproduce per-segment boundaries, so the
        // final flush is one delta with the full text and no segment metadata.
        let spilled_conn = assistant_completion_test_conn();
        let spilled = FinalizeAssistantMessageInput {
            message_id: "spilled",
            segments_spilled: true,
            ..input
        };
        assert!(finalize_assistant_message(&spilled_conn, &spilled).unwrap());
        let payloads = message_sent_payloads(&spilled_conn);
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0]["text"], "Plan: scan files.Done.");
        assert!(payloads[0].get("segmentStartedAt").is_none());
        assert!(payloads[0].get("segmentSequence").is_none());
        assert_eq!(payloads[1]["text"], "Plan: scan files.Done.");

        // A single buffered segment still carries its own boundary metadata.
        let single_conn = assistant_completion_test_conn();
        let single_segment = vec![AssistantTextSegment {
            text: "Only answer".into(),
            started_at: Some("2026-01-01T00:00:05.000Z".into()),
            sequence: Some(21),
        }];
        let single = FinalizeAssistantMessageInput {
            message_id: "single",
            buffered_text: "Only answer",
            segments: &single_segment,
            ..input
        };
        assert!(finalize_assistant_message(&single_conn, &single).unwrap());
        let payloads = message_sent_payloads(&single_conn);
        assert_eq!(payloads.len(), 2);
        assert_eq!(
            payloads[0]["segmentStartedAt"],
            "2026-01-01T00:00:05.000Z"
        );
        assert_eq!(payloads[0]["segmentSequence"], 21);
        assert_eq!(payloads[1]["text"], "Only answer");
    }

    #[test]
    fn finalize_assistant_message_projects_async_questions_payload_and_history() {
        let conn = assistant_completion_test_conn();
        let attachments_dir = std::env::temp_dir();
        let questions = json!([{"title": "When does it happen?", "options": ["On launch", "On reconnect"]}]);
        let input = FinalizeAssistantMessageInput {
            thread_id: "thread",
            message_id: "question",
            turn_id: "turn",
            buffered_text: "",
            fallback_text: None,
            async_questions: Some(&questions),
            segments: &[],
            segments_spilled: false,
            attachments_dir: &attachments_dir,
        };
        assert!(finalize_assistant_message(&conn, &input).unwrap());
        let payloads = message_sent_payloads(&conn);
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0]["text"], "");
        assert_eq!(payloads[0]["streaming"], false);
        assert_eq!(payloads[0]["asyncUserInput"]["questions"], questions);
        let stored = message_row(&conn, "question").unwrap();
        assert_eq!(stored.0, "");
        assert_eq!(stored.1, 0);
        let stored_async: Value = serde_json::from_str(stored.2.as_deref().unwrap()).unwrap();
        assert_eq!(stored_async["questions"], questions);

        // An existing async user-input payload wins over a new command's
        // questions while the completion text still comes from the row.
        let existing_conn = assistant_completion_test_conn();
        existing_conn
            .execute(
                "INSERT INTO projection_thread_messages \
                 (message_id, thread_id, turn_id, role, text, is_streaming, created_at, updated_at, \
                  attachments_json, source, starts_new_turn, async_user_input_json) \
                 VALUES ('question', 'thread', 'turn', 'assistant', 'Which option?', 1, \
                         'now', 'now', '[]', 'native', 0, ?1)",
                params![json!({"questions": [{"title": "Old question"}]}).to_string()],
            )
            .unwrap();
        let existing = FinalizeAssistantMessageInput {
            buffered_text: "",
            ..input
        };
        assert!(finalize_assistant_message(&existing_conn, &existing).unwrap());
        let payloads = message_sent_payloads(&existing_conn);
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0]["text"], "Which option?");
        assert_eq!(
            payloads[0]["asyncUserInput"]["questions"][0]["title"],
            "Old question"
        );
    }

    #[test]
    fn append_assistant_text_non_streaming_finalizes_and_skips_empty() {
        let conn = assistant_completion_test_conn();
        // No text and no existing row: no empty row and no events.
        append_assistant_text(&conn, "thread", "empty", "turn", "", false).unwrap();
        assert!(message_row(&conn, "empty").is_none());
        assert!(message_sent_payloads(&conn).is_empty());

        // Buffered final text is dispatched as a final delta before completion.
        append_assistant_text(&conn, "thread", "final", "turn", "Final answer", false).unwrap();
        let payloads = message_sent_payloads(&conn);
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0]["text"], "Final answer");
        assert_eq!(payloads[0]["streaming"], true);
        assert_eq!(payloads[1]["text"], "Final answer");
        assert_eq!(payloads[1]["streaming"], false);
        assert_eq!(
            message_row(&conn, "final").unwrap(),
            ("Final answer".to_string(), 0, None)
        );

        // Streaming deltas carry boundary metadata only when a segment starts,
        // and completion reports the accumulated row text.
        append_assistant_text(&conn, "thread", "streamed", "turn", "Hello ", true).unwrap();
        append_assistant_text(&conn, "thread", "streamed", "turn", "world", true).unwrap();
        append_assistant_text(&conn, "thread", "streamed", "turn", "", false).unwrap();
        let streamed_payloads: Vec<Value> = message_sent_payloads(&conn)
            .into_iter()
            .filter(|payload| payload["messageId"] == "streamed")
            .collect();
        assert_eq!(streamed_payloads.len(), 3);
        assert!(streamed_payloads[0].get("segmentStartedAt").is_some());
        assert!(streamed_payloads[0].get("segmentSequence").is_some());
        assert!(streamed_payloads[1].get("segmentStartedAt").is_none());
        assert_eq!(streamed_payloads[2]["streaming"], false);
        assert_eq!(streamed_payloads[2]["text"], "Hello world");
        assert_eq!(
            message_row(&conn, "streamed").unwrap(),
            ("Hello world".to_string(), 0, None)
        );
    }

    #[test]
    fn acp_buffered_text_state_splits_segments_at_row_boundaries() {
        let conn = assistant_completion_test_conn();
        let attachments_dir = std::env::temp_dir();
        let mut state = AssistantTextState::new(true);
        state.push_chunk("Plan: ", "2026-01-01T00:00:00.000Z", 101);
        state.push_chunk("scan files.", "2026-01-01T00:00:00.500Z", 102);
        state
            .flush_pending(&conn, "thread", "msg", "turn")
            .unwrap();
        assert!(message_row(&conn, "msg").is_none(), "buffered delivery holds text");
        assert!(message_sent_payloads(&conn).is_empty());
        state.mark_row_boundary();
        state.push_chunk("Done.", "2026-01-01T00:00:10.000Z", 103);
        state
            .flush_pending(&conn, "thread", "msg", "turn")
            .unwrap();
        assert!(message_sent_payloads(&conn).is_empty());

        assert!(
            state
                .finish(&conn, "thread", "msg", "turn", &attachments_dir, None)
                .unwrap()
        );
        let payloads = message_sent_payloads(&conn);
        assert_eq!(payloads.len(), 3);
        assert_eq!(payloads[0]["text"], "Plan: scan files.");
        assert_eq!(payloads[0]["segmentStartedAt"], "2026-01-01T00:00:00.000Z");
        assert_eq!(payloads[0]["segmentSequence"], 101);
        assert_eq!(payloads[1]["text"], "Done.");
        assert_eq!(payloads[1]["segmentStartedAt"], "2026-01-01T00:00:10.000Z");
        assert_eq!(payloads[1]["segmentSequence"], 103);
        assert_eq!(payloads[2]["text"], "Plan: scan files.Done.");
        assert_eq!(payloads[2]["streaming"], false);
        assert_eq!(
            message_row(&conn, "msg").unwrap(),
            ("Plan: scan files.Done.".to_string(), 0, None)
        );

        // Buffered empty turn skips completion entirely.
        let mut empty = AssistantTextState::new(true);
        assert!(
            !empty
                .finish(&conn, "thread", "empty-msg", "turn", &attachments_dir, None)
                .unwrap()
        );
        assert!(message_row(&conn, "empty-msg").is_none());
    }

    #[test]
    fn acp_buffered_text_state_spills_oversized_buffer() {
        let conn = assistant_completion_test_conn();
        let attachments_dir = std::env::temp_dir();
        let mut state = AssistantTextState::new(true);
        let oversized = "x".repeat(24_001);
        state.push_chunk(&oversized, "2026-01-01T00:00:00.000Z", 301);
        state
            .flush_pending(&conn, "thread", "spilled", "turn")
            .unwrap();
        assert!(state.segments_spilled);
        assert!(state.buffered_text.is_empty());
        assert!(
            state
                .finish(&conn, "thread", "spilled", "turn", &attachments_dir, None)
                .unwrap()
        );
        let payloads = message_sent_payloads(&conn);
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0]["text"].as_str().unwrap().len(), 24_001);
        assert!(payloads[0].get("segmentStartedAt").is_none());
        assert_eq!(payloads[1]["streaming"], false);
        assert_eq!(payloads[1]["text"].as_str().unwrap().len(), 24_001);
    }

    #[test]
    fn acp_streaming_text_state_marks_segment_boundaries() {
        let conn = assistant_completion_test_conn();
        let attachments_dir = std::env::temp_dir();
        let mut state = AssistantTextState::new(false);
        state.push_chunk("A", "2026-01-01T00:00:00.000Z", 201);
        state
            .flush_pending(&conn, "thread", "msg", "turn")
            .unwrap();
        state.push_chunk("B", "2026-01-01T00:00:01.000Z", 202);
        state
            .flush_pending(&conn, "thread", "msg", "turn")
            .unwrap();
        state.mark_row_boundary();
        state.push_chunk("C", "2026-01-01T00:00:02.000Z", 203);
        assert!(
            state
                .finish(&conn, "thread", "msg", "turn", &attachments_dir, None)
                .unwrap()
        );
        let payloads = message_sent_payloads(&conn);
        assert_eq!(payloads.len(), 4);
        assert_eq!(payloads[0]["text"], "A");
        assert_eq!(payloads[0]["segmentStartedAt"], "2026-01-01T00:00:00.000Z");
        assert_eq!(payloads[0]["segmentSequence"], 201);
        assert_eq!(payloads[1]["text"], "B");
        assert!(payloads[1].get("segmentStartedAt").is_none());
        assert_eq!(payloads[2]["text"], "C");
        assert_eq!(payloads[2]["segmentStartedAt"], "2026-01-01T00:00:02.000Z");
        assert_eq!(payloads[2]["segmentSequence"], 203);
        assert_eq!(payloads[3]["streaming"], false);
        assert_eq!(payloads[3]["text"], "ABC");
    }

    #[test]
    fn acp_assistant_text_tracker_splits_at_server_request_row_boundary() {
        let conn = assistant_completion_test_conn();
        let attachments_dir = std::env::temp_dir();
        let tracker = AssistantTextTracker::new(false, "thread", "msg", "turn");
        tracker.push_chunk("Before ", "2026-01-01T00:00:00.000Z", 401);
        tracker.flush_as_row_boundary_with_conn(&conn);
        tracker.push_chunk("After", "2026-01-01T00:00:05.000Z", 403);
        assert!(tracker.finish_with_conn(&conn, &attachments_dir).unwrap());
        let payloads = message_sent_payloads(&conn);
        assert_eq!(payloads.len(), 3);
        assert_eq!(payloads[0]["text"], "Before ");
        assert_eq!(payloads[0]["segmentSequence"], 401);
        assert_eq!(payloads[1]["text"], "After");
        assert_eq!(
            payloads[1]["segmentStartedAt"],
            "2026-01-01T00:00:05.000Z"
        );
        assert_eq!(payloads[1]["segmentSequence"], 403);
        assert_eq!(payloads[2]["streaming"], false);
        assert_eq!(payloads[2]["text"], "Before After");
    }

    #[test]
    fn acp_provider_runtime_sequence_is_monotonic_across_events() {
        let first = next_provider_runtime_sequence();
        let second = next_provider_runtime_sequence();
        assert!(first >= 1);
        assert!(second > first);
    }

    #[test]
    fn acp_late_item_completion_fallback_settles_skipped_empty_turn_once() {
        let conn = assistant_completion_test_conn();
        let attachments_dir = std::env::temp_dir();
        let tracker = AssistantTextTracker::new(true, "thread", "late-fallback", "turn");
        assert!(!tracker.finish_with_conn(&conn, &attachments_dir).unwrap());
        assert!(message_sent_payloads(&conn).is_empty());

        assert!(
            tracker
                .finish_with_conn_and_fallback(&conn, &attachments_dir, Some("Late answer"))
                .unwrap()
        );
        let payloads = message_sent_payloads(&conn);
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0]["text"], "Late answer");
        assert_eq!(payloads[1]["text"], "Late answer");
        assert_eq!(payloads[1]["streaming"], false);
        assert_eq!(
            message_row(&conn, "late-fallback").unwrap(),
            ("Late answer".to_string(), 0, None)
        );
        // The same fallback is not applied a second time.
        assert!(
            !tracker
                .finish_with_conn_and_fallback(&conn, &attachments_dir, Some("Late answer"))
                .unwrap()
        );
        assert_eq!(message_sent_payloads(&conn).len(), 2);
    }

    #[test]
    fn acp_buffered_late_text_settles_idempotently_after_terminal() {
        let conn = assistant_completion_test_conn();
        let attachments_dir = std::env::temp_dir();
        let tracker = AssistantTextTracker::new(true, "thread", "late-buffered", "turn");
        tracker.push_chunk("Answer.", "2026-01-01T00:00:00.000Z", 501);
        tracker.flush_pending_with_conn(&conn);
        assert!(tracker.finish_with_conn(&conn, &attachments_dir).unwrap());
        assert_eq!(message_sent_payloads(&conn).len(), 2);
        assert_eq!(
            message_row(&conn, "late-buffered").unwrap(),
            ("Answer.".to_string(), 0, None)
        );

        // Late buffered text after the terminal event stays held.
        tracker.push_chunk(" Tail.", "2026-01-01T00:00:01.000Z", 502);
        tracker.flush_pending_with_conn(&conn);
        assert_eq!(message_sent_payloads(&conn).len(), 2);
        assert_eq!(
            message_row(&conn, "late-buffered").unwrap(),
            ("Answer.".to_string(), 0, None)
        );

        assert!(tracker.finish_with_conn(&conn, &attachments_dir).unwrap());
        let payloads = message_sent_payloads(&conn);
        assert_eq!(payloads.len(), 4);
        assert_eq!(payloads[2]["text"], " Tail.");
        assert_eq!(payloads[2]["streaming"], true);
        assert!(payloads[2]["segmentStartedAt"].is_string());
        assert_eq!(payloads[2]["segmentSequence"], 502);
        assert_eq!(payloads[3]["streaming"], false);
        assert_eq!(payloads[3]["text"], "Answer. Tail.");
        assert_eq!(
            message_row(&conn, "late-buffered").unwrap(),
            ("Answer. Tail.".to_string(), 0, None)
        );

        // Repeating the late settlement emits nothing new.
        assert!(!tracker.finish_with_conn(&conn, &attachments_dir).unwrap());
        assert_eq!(message_sent_payloads(&conn).len(), 4);

        // A retried row with the already-applied sequence does not duplicate.
        tracker.push_chunk(" Tail.", "2026-01-01T00:00:01.000Z", 502);
        tracker.flush_pending_with_conn(&conn);
        assert!(!tracker.finish_with_conn(&conn, &attachments_dir).unwrap());
        assert_eq!(message_sent_payloads(&conn).len(), 4);
        assert_eq!(
            message_row(&conn, "late-buffered").unwrap(),
            ("Answer. Tail.".to_string(), 0, None)
        );

        // A later late batch gets a fresh completion identity and appends.
        tracker.push_chunk(" More.", "2026-01-01T00:00:02.000Z", 503);
        tracker.flush_pending_with_conn(&conn);
        assert!(tracker.finish_with_conn(&conn, &attachments_dir).unwrap());
        let payloads = message_sent_payloads(&conn);
        assert_eq!(payloads.len(), 6);
        assert_eq!(payloads[4]["text"], " More.");
        assert_eq!(payloads[5]["text"], "Answer. Tail. More.");
        assert_eq!(payloads[5]["streaming"], false);
        assert_eq!(
            message_row(&conn, "late-buffered").unwrap(),
            ("Answer. Tail. More.".to_string(), 0, None)
        );
    }

    #[test]
    fn acp_late_streaming_delta_keeps_settled_row_and_dedupes_retries() {
        let conn = assistant_completion_test_conn();
        let attachments_dir = std::env::temp_dir();
        let tracker = AssistantTextTracker::new(false, "thread", "late-streamed", "turn");
        tracker.push_chunk("Answer.", "2026-01-01T00:00:00.000Z", 511);
        tracker.flush_pending_with_conn(&conn);
        assert!(tracker.finish_with_conn(&conn, &attachments_dir).unwrap());
        assert_eq!(message_sent_payloads(&conn).len(), 2);
        assert_eq!(
            message_row(&conn, "late-streamed").unwrap(),
            ("Answer.".to_string(), 0, None)
        );

        tracker.push_chunk(" Tail.", "2026-01-01T00:00:01.000Z", 512);
        tracker.flush_pending_with_conn(&conn);
        let payloads = message_sent_payloads(&conn);
        assert_eq!(payloads.len(), 3);
        assert_eq!(payloads[2]["text"], "Answer. Tail.");
        assert_eq!(payloads[2]["streaming"], false);
        assert_eq!(
            message_row(&conn, "late-streamed").unwrap(),
            ("Answer. Tail.".to_string(), 0, None)
        );

        // A repeated late sequence must not append the delta twice.
        tracker.push_chunk(" Tail.", "2026-01-01T00:00:01.000Z", 512);
        tracker.flush_pending_with_conn(&conn);
        assert_eq!(message_sent_payloads(&conn).len(), 3);
        assert_eq!(
            message_row(&conn, "late-streamed").unwrap(),
            ("Answer. Tail.".to_string(), 0, None)
        );
        // Finalizing a late-streamed message is a no-op.
        assert!(!tracker.finish_with_conn(&conn, &attachments_dir).unwrap());
    }

    #[test]
    fn acp_steer_to_streaming_flushes_buffered_text_live() {
        let conn = assistant_completion_test_conn();
        let attachments_dir = std::env::temp_dir();
        let tracker = AssistantTextTracker::new(true, "thread", "steered", "turn");
        tracker.push_chunk("Plan: ", "2026-01-01T00:00:00.000Z", 521);
        tracker.flush_pending_with_conn(&conn);
        assert!(message_sent_payloads(&conn).is_empty());

        assert!(
            tracker
                .switch_delivery_mode_with_conn(&conn, &attachments_dir, false)
                .unwrap()
        );
        let payloads = message_sent_payloads(&conn);
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0]["text"], "Plan: ");
        assert_eq!(payloads[0]["streaming"], true);
        assert_eq!(payloads[0]["segmentSequence"], 521);
        assert_eq!(
            message_row(&conn, "steered").unwrap(),
            ("Plan: ".to_string(), 1, None)
        );

        // Following chunks now stream immediately instead of buffering.
        tracker.push_chunk("live", "2026-01-01T00:00:01.000Z", 522);
        tracker.flush_pending_with_conn(&conn);
        let payloads = message_sent_payloads(&conn);
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[1]["text"], "live");
        assert_eq!(payloads[1]["streaming"], true);
        assert!(payloads[1].get("segmentStartedAt").is_none());
        assert!(tracker.finish_with_conn(&conn, &attachments_dir).unwrap());
        assert_eq!(
            message_row(&conn, "steered").unwrap(),
            ("Plan: live".to_string(), 0, None)
        );
    }

    #[test]
    fn acp_late_update_routes_to_finalized_tracker_and_settles_on_boundary() {
        let conn = assistant_completion_test_conn();
        let attachments_dir = std::env::temp_dir();
        let tracker = Arc::new(AssistantTextTracker::new(
            true,
            "thread",
            "late-route",
            "turn",
        ));
        tracker.push_chunk("Answer.", "2026-01-01T00:00:00.000Z", 531);
        tracker.flush_pending_with_conn(&conn);
        assert!(tracker.finish_with_conn(&conn, &attachments_dir).unwrap());
        assert_eq!(message_sent_payloads(&conn).len(), 2);

        let update = json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": " Tail."}
        });
        assert!(apply_late_acp_update(
            &conn,
            "thread",
            &tracker,
            "cursor",
            "late-acp-session-test",
            None,
            None,
            &update,
            532
        ));
        assert_eq!(message_sent_payloads(&conn).len(), 2);
        assert_eq!(
            message_row(&conn, "late-route").unwrap(),
            ("Answer.".to_string(), 0, None)
        );

        let key = "late-acp-route-thread-test";
        register_late_acp_assistant(
            key,
            "late-acp-session-test",
            "cursor",
            None,
            tracker.clone(),
            None,
        );
        assert!(settle_late_acp_assistants_for_thread(&conn, key, &attachments_dir).unwrap());
        clear_late_acp_assistants_for_thread(key);
        let payloads = message_sent_payloads(&conn);
        assert_eq!(payloads.len(), 4);
        assert_eq!(payloads[3]["text"], "Answer. Tail.");
        assert_eq!(payloads[3]["streaming"], false);
        assert_eq!(
            message_row(&conn, "late-route").unwrap(),
            ("Answer. Tail.".to_string(), 0, None)
        );
        // Settling again is a no-op.
        assert!(!settle_late_acp_assistants_for_thread(&conn, key, &attachments_dir).unwrap());
        assert_eq!(message_sent_payloads(&conn).len(), 4);
    }

    #[test]
    fn acp_active_tracker_flush_on_steer_mode_applies_to_registered_turn() {
        let conn = assistant_completion_test_conn();
        let attachments_dir = std::env::temp_dir();
        let key = "late-acp-steer-thread-test";
        let tracker = Arc::new(AssistantTextTracker::new(true, key, "msg", "turn"));
        tracker.push_chunk("held", "2026-01-01T00:00:00.000Z", 541);
        tracker.flush_pending_with_conn(&conn);
        let guard = register_active_assistant_tracker(key, tracker.clone());
        apply_assistant_delivery_mode_for_steer(&conn, key, "streaming").unwrap();
        let payloads = message_sent_payloads(&conn);
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0]["text"], "held");
        assert_eq!(payloads[0]["streaming"], true);
        drop(guard);
        // Guard removal means a later steer no longer touches the tracker.
        apply_assistant_delivery_mode_for_steer(&conn, key, "streaming").unwrap();
        let _ = attachments_dir;
    }

    fn activity_payload(
        conn: &Connection,
        activity_id: &str,
    ) -> Option<(Value, String, i64)> {
        conn.query_row(
            "SELECT payload_json, created_at, sequence FROM projection_thread_activities \
             WHERE activity_id = ?1",
            params![activity_id],
            |row| {
                let raw: String = row.get(0)?;
                Ok((
                    serde_json::from_str(&raw).unwrap(),
                    row.get(1)?,
                    row.get(2)?,
                ))
            },
        )
        .ok()
    }

    fn activity_event_count(conn: &Connection) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM orchestration_events \
             WHERE event_type = 'thread.activity-appended'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn bound_activity_data_leaves_small_payloads_untouched() {
        let data = json!({
            "toolCallId": "toolu_1",
            "input": {"command": "echo hi"},
            "result": {"content": "hi"},
        });
        assert_eq!(bound_activity_data(&data), data);
    }

    #[test]
    fn bound_activity_data_truncates_pathological_payload_with_metadata() {
        let mut data = serde_json::Map::new();
        for index in 0..120 {
            data.insert(
                format!("field-{index:03}"),
                Value::String("x".repeat(3_000)),
            );
        }
        let bounded = bound_activity_data(&Value::Object(data));
        assert_eq!(bounded["__synaraTruncated"], json!(true));
        assert!(
            bounded["originalJsonChars"].as_u64().unwrap() > 300_000,
            "metadata should retain the original serialized size"
        );
        assert!(
            js_string_len(&serde_json::to_string(&bounded).unwrap()) <= 16_000,
            "bounded data must fit the shared activity data cap"
        );
    }

    #[test]
    fn bound_activity_data_keeps_priority_keys_and_reports_omissions() {
        let mut data = serde_json::Map::new();
        data.insert("output".to_string(), Value::String("x".repeat(400)));
        for index in 0..80 {
            data.insert(
                format!("filler-{index:03}"),
                Value::String("y".repeat(200)),
            );
        }
        let bounded = bound_activity_data(&Value::Object(data));
        assert_eq!(bounded["__synaraTruncated"], json!(true));
        assert_eq!(bounded["omittedKeys"], json!(80 + 1 - 64));
        assert!(
            bounded.get("output").is_some(),
            "ranked keys must survive object-key truncation"
        );
    }

    #[test]
    fn bound_activity_data_truncates_long_strings_and_arrays() {
        let bounded_string = bound_activity_data(&json!({
            "output": "y".repeat(20_000),
        }));
        let output = bounded_string["output"].as_str().unwrap();
        assert_eq!(js_string_len(output), 2_000);
        assert!(output.ends_with("... [truncated]"));
        assert_eq!(bounded_string["__synaraTruncated"], json!(true));

        let items: Vec<Value> = (0..30)
            .map(|_| Value::String("z".repeat(600)))
            .collect();
        let bounded_array = bound_activity_data(&Value::Array(items));
        assert_eq!(bounded_array["__synaraTruncated"], json!(true));
        let retained = bounded_array["value"].as_array().unwrap();
        assert_eq!(retained.len(), 25);
        assert_eq!(retained[24]["__synaraTruncated"], json!(true));
        assert_eq!(retained[24]["omittedItems"], json!(6));
    }

    #[test]
    fn bound_activity_data_falls_back_to_preview_for_deep_payloads() {
        let mut nested = Value::Array(vec![Value::String("x".repeat(800)); 12]);
        for _ in 0..3 {
            nested = Value::Array(vec![nested; 12]);
        }
        let bounded = bound_activity_data(&nested);
        assert_eq!(bounded["__synaraTruncated"], json!(true));
        assert!(bounded.get("value").is_none());
        let preview = bounded["preview"].as_str().unwrap();
        assert!(js_string_len(preview) <= 2_000);
        assert!(preview.ends_with("... [truncated]"));
    }

    #[test]
    fn requested_permission_profile_derives_and_bounds_permissions() {
        let args = json!({
            "reason": "Needs package metadata",
            "permissions": {
                "network": {"enabled": true},
                "fileSystem": {"read": ["/tmp/example"]},
            },
        });
        let profile = requested_permission_profile("permissions_approval", &args)
            .expect("permissions profile");
        assert_eq!(
            profile,
            json!({
                "network": {"enabled": true},
                "fileSystem": {"read": ["/tmp/example"]},
            })
        );
        assert_eq!(
            requested_permission_profile("command_execution_approval", &args),
            None
        );
        assert_eq!(
            requested_permission_profile("permissions_approval", &json!({"permissions": {}})),
            None
        );
        assert_eq!(
            requested_permission_profile("permissions_approval", &json!({})),
            None
        );

        let mut permissions = serde_json::Map::new();
        for index in 0..120 {
            permissions.insert(
                format!("field-{index:03}"),
                json!({"enabled": true, "value": "x".repeat(3_000)}),
            );
        }
        let oversized =
            requested_permission_profile("permissions_approval", &json!({"permissions": permissions}))
                .expect("bounded permissions profile");
        assert_eq!(oversized["__synaraTruncated"], json!(true));
        assert!(oversized["originalJsonChars"].as_u64().unwrap() > 300_000);
        assert!(js_string_len(&serde_json::to_string(&oversized).unwrap()) <= 16_000);
    }

    #[test]
    fn sensitive_keys_and_redaction_match_upstream_rules() {
        for key in [
            "Authorization",
            "api_key",
            "x-api-key",
            "accessToken",
            "refresh_token",
            "clientSecret",
            "password",
            "OPENAI_API_KEY",
        ] {
            assert!(is_sensitive_key(key), "expected sensitive: {key}");
        }
        for key in ["network", "fileSystem", "max_tokens", "total_tokens", "repo", "key"] {
            assert!(!is_sensitive_key(key), "expected benign: {key}");
        }
        let redacted = redact_sensitive_json_fields(&json!({
            "repo": "synara",
            "token": "ghp_live_secret",
            "headers": {"Authorization": "Bearer live-secret", "Accept": "application/json"},
            "max_tokens": 5,
        }));
        assert_eq!(
            redacted,
            json!({
                "repo": "synara",
                "token": "[redacted]",
                "headers": {"Authorization": "[redacted]", "Accept": "application/json"},
                "max_tokens": 5,
            })
        );
        let profile = requested_permission_profile(
            "permissions_approval",
            &json!({"permissions": {"network": {"enabled": true}, "token": "live-secret"}}),
        )
        .unwrap();
        assert_eq!(profile["network"], json!({"enabled": true}));
        assert_eq!(profile["token"], json!("[redacted]"));
    }

    #[test]
    fn activity_write_bounds_only_oversized_data_fields() {
        let conn = assistant_completion_test_conn();
        let small = json!({
            "itemType": "command_execution",
            "status": "completed",
            "data": {"rawInput": {"command": "echo hi"}, "rawOutput": {"output": "hi"}},
        });
        upsert_activity(
            &conn,
            "small",
            "thread",
            "turn",
            "tool",
            "tool.completed",
            "Small",
            &small,
        )
        .unwrap();
        let (stored, _, _) = activity_payload(&conn, "small").unwrap();
        assert_eq!(stored, small);

        let large_data = json!({
            "rawInput": {"command": "bun run something"},
            "rawOutput": {
                "stdout": "line\n".repeat(20_000),
                "stderr": "line\n".repeat(20_000),
            },
            "item": {"command": "bun run something"},
        });
        upsert_activity(
            &conn,
            "large",
            "thread",
            "turn",
            "tool",
            "tool.completed",
            "Large",
            &json!({
                "itemType": "command_execution",
                "status": "completed",
                "data": large_data,
            }),
        )
        .unwrap();
        let (stored, _, _) = activity_payload(&conn, "large").unwrap();
        assert_eq!(stored["itemType"], "command_execution");
        assert_eq!(stored["status"], "completed");
        assert_eq!(stored["data"]["__synaraTruncated"], json!(true));
        assert_eq!(
            stored["data"]["rawInput"]["command"],
            json!("bun run something")
        );
        assert!(
            js_string_len(&serde_json::to_string(&stored["data"]).unwrap()) <= 16_000
        );
        assert!(
            js_string_len(stored["data"]["rawOutput"]["stdout"].as_str().unwrap()) < 3_000
        );
    }

    #[test]
    fn reasoning_activity_refuses_reopen_and_deduplicates_terminal_events() {
        let conn = assistant_completion_test_conn();
        assert!(upsert_reasoning_activity(
            &conn, "thread", "turn", "item-1", "First.", "inProgress",
        )
        .unwrap());
        assert_eq!(activity_event_count(&conn), 1);
        let (_, created_at, sequence) =
            activity_payload(&conn, "reasoning-thread-turn-item-1").unwrap();

        assert!(upsert_reasoning_activity(
            &conn, "thread", "turn", "item-1", "Done.", "completed",
        )
        .unwrap());
        assert_eq!(activity_event_count(&conn), 2);

        // A delayed delta must not reopen the completed row.
        assert!(!upsert_reasoning_activity(
            &conn, "thread", "turn", "item-1", "Late delta.", "inProgress",
        )
        .unwrap());
        assert_eq!(activity_event_count(&conn), 2);
        let (payload, row_created_at, row_sequence) =
            activity_payload(&conn, "reasoning-thread-turn-item-1").unwrap();
        assert_eq!(payload["status"], "completed");
        assert_eq!(payload["detail"], "Done.");
        assert_eq!(row_created_at, created_at);
        assert_eq!(row_sequence, sequence);

        // Repeating the same payload emits no duplicate activity event.
        assert!(!upsert_reasoning_activity(
            &conn, "thread", "turn", "item-1", "Done.", "completed",
        )
        .unwrap());
        assert_eq!(activity_event_count(&conn), 2);

        // A completed snapshot refines the detail without moving the row.
        assert!(upsert_reasoning_activity(
            &conn, "thread", "turn", "item-1", "Done refined.", "completed",
        )
        .unwrap());
        assert_eq!(activity_event_count(&conn), 3);
        let (payload, row_created_at, row_sequence) =
            activity_payload(&conn, "reasoning-thread-turn-item-1").unwrap();
        assert_eq!(payload["detail"], "Done refined.");
        assert_eq!(row_created_at, created_at);
        assert_eq!(row_sequence, sequence);

        // Failure is final even against a later completion.
        assert!(upsert_reasoning_activity(
            &conn, "thread", "turn", "item-2", "Broken.", "failed",
        )
        .unwrap());
        assert!(!upsert_reasoning_activity(
            &conn, "thread", "turn", "item-2", "Recovered.", "completed",
        )
        .unwrap());
        assert_eq!(
            activity_payload(&conn, "reasoning-thread-turn-item-2")
                .unwrap()
                .0["status"],
            "failed"
        );
    }

    #[test]
    fn acp_late_reasoning_chunk_is_held_and_settles_once_at_boundary() {
        let conn = assistant_completion_test_conn();
        let attachments_dir = std::env::temp_dir();
        let reasoning = Arc::new(AcpReasoningTracker::new("thread", "turn"));
        let tracker = Arc::new(AssistantTextTracker::new(
            false,
            "thread",
            "late-reasoning",
            "turn",
        ));
        assert!(reasoning.push_chunk(&conn, "First thought.").unwrap());
        assert!(reasoning.close_segment(&conn, "completed").unwrap());
        let events_before_late = activity_event_count(&conn);
        let first = activity_payload(&conn, "reasoning-thread-turn-acp-reasoning-1").unwrap();
        assert_eq!(first.0["status"], "completed");
        assert_eq!(first.0["detail"], "First thought.");

        let update = json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": {"type": "text", "text": " Late thought."}
        });
        assert!(apply_late_acp_update(
            &conn,
            "thread",
            &tracker,
            "cursor",
            "late-acp-reasoning-session",
            None,
            Some(&reasoning),
            &update,
            701
        ));
        // Held late text neither reopens nor duplicates the settled row.
        assert_eq!(activity_event_count(&conn), events_before_late);
        assert_eq!(
            activity_payload(&conn, "reasoning-thread-turn-acp-reasoning-1").unwrap(),
            first
        );

        let key = "late-acp-reasoning-thread-test";
        register_late_acp_assistant(
            key,
            "late-acp-reasoning-session",
            "cursor",
            None,
            tracker.clone(),
            Some(reasoning.clone()),
        );
        assert!(settle_late_acp_assistants_for_thread(&conn, key, &attachments_dir).unwrap());
        assert_eq!(activity_event_count(&conn), events_before_late + 1);
        let second = activity_payload(&conn, "reasoning-thread-turn-acp-reasoning-2").unwrap();
        assert_eq!(second.0["status"], "completed");
        assert_eq!(second.0["detail"], "Late thought.");
        assert_eq!(
            activity_payload(&conn, "reasoning-thread-turn-acp-reasoning-1").unwrap(),
            first
        );

        // Settling again is a no-op.
        assert!(!settle_late_acp_assistants_for_thread(&conn, key, &attachments_dir).unwrap());
        assert_eq!(activity_event_count(&conn), events_before_late + 1);
        clear_late_acp_assistants_for_thread(key);
    }

    fn context_window_rows(conn: &Connection) -> Vec<(Option<String>, Value)> {
        let mut statement = conn
            .prepare(
                "SELECT turn_id, payload_json FROM projection_thread_activities \
                 WHERE thread_id = 'thread' AND kind = 'context-window.updated' \
                 ORDER BY sequence, rowid",
            )
            .unwrap();
        statement
            .query_map([], |row| {
                let raw: String = row.get(1)?;
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    serde_json::from_str::<Value>(&raw).unwrap(),
                ))
            })
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    }

    fn event_count(conn: &Connection, event_type: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM orchestration_events WHERE event_type = ?1",
            params![event_type],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn acp_usage_update_projects_deduped_context_window_activity() {
        let conn = assistant_completion_test_conn();
        let turn = "turn-acp-usage-test";

        let first = json!({
            "sessionUpdate": "usage_update",
            "size": 1_000_000,
            "used": 42_000,
            "cost": {"amount": 0.2, "currency": "USD"},
        });
        assert!(
            apply_acp_usage_update(
                &conn,
                "thread",
                turn,
                "cursor",
                "session-1",
                Some("gen-usage"),
                &first,
                None,
                true,
            )
            .unwrap()
        );
        let rows = context_window_rows(&conn);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0.as_deref(), Some(turn));
        assert_eq!(rows[0].1["usedTokens"], json!(42_000));
        assert_eq!(rows[0].1["compactsAutomatically"], json!(true));
        assert!(
            (rows[0].1["usedPercent"].as_f64().unwrap() - 4.2).abs() < 1e-9,
            "unexpected usedPercent: {}",
            rows[0].1["usedPercent"]
        );
        assert_eq!(rows[0].1["maxTokens"], json!(1_000_000));
        assert_eq!(rows[0].1["provider"], json!("cursor"));
        assert_eq!(rows[0].1["usageSessionId"], json!("session-1"));
        assert_eq!(activity_event_count(&conn), 1);
        assert_eq!(event_count(&conn, "thread.token-usage.updated"), 1);
        assert_eq!(
            acp_session_cost_usd(&conn, "thread", "session-1", Some("gen-usage")),
            Some(0.2)
        );

        // Identical consecutive snapshots keep the projected activity deduped
        // while still journaling the runtime usage event upstream.
        assert!(
            apply_acp_usage_update(
                &conn,
                "thread",
                turn,
                "cursor",
                "session-1",
                Some("gen-usage"),
                &first,
                None,
                true,
            )
            .unwrap()
        );
        assert_eq!(context_window_rows(&conn).len(), 1);
        assert_eq!(activity_event_count(&conn), 1);
        assert_eq!(event_count(&conn, "thread.token-usage.updated"), 2);

        // A changed snapshot appends a new row; the session cost carries
        // forward even though this update omits the cost field.
        let changed = json!({"sessionUpdate": "usage_update", "size": 1_000_000, "used": 43_000});
        assert!(
            apply_acp_usage_update(
                &conn,
                "thread",
                turn,
                "cursor",
                "session-1",
                Some("gen-usage"),
                &changed,
                None,
                true,
            )
            .unwrap()
        );
        let rows = context_window_rows(&conn);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].1["usedTokens"], json!(43_000));
        assert_eq!(rows[1].1["usageSessionId"], json!("session-1"));
        assert_eq!(activity_event_count(&conn), 2);
        assert_eq!(event_count(&conn, "thread.token-usage.updated"), 3);
        assert_eq!(
            acp_session_cost_usd(&conn, "thread", "session-1", Some("gen-usage")),
            Some(0.2)
        );
        let live_usage = TURN_USAGE
            .lock()
            .unwrap()
            .get(turn)
            .cloned()
            .expect("live turn usage cached");
        assert_eq!(live_usage["usedTokens"], json!(43_000));
        assert!(live_usage.get("costAmount").is_none());
        TURN_USAGE.lock().unwrap().remove(turn);

        // A zero-percent snapshot with a known window is still projected.
        let zero = json!({"sessionUpdate": "usage_update", "size": 1_000_000, "used": 0});
        assert!(
            apply_acp_usage_update(
                &conn,
                "thread",
                turn,
                "cursor",
                "session-1",
                Some("gen-usage"),
                &zero,
                None,
                true,
            )
            .unwrap()
        );
        let rows = context_window_rows(&conn);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].1["usedTokens"], json!(0));
        assert_eq!(rows[2].1["usedPercent"], json!(0.0));
        assert_eq!(rows[2].1["maxTokens"], json!(1_000_000));
        TURN_USAGE.lock().unwrap().remove(turn);
    }

    #[test]
    fn acp_late_usage_update_appends_deduped_activity_without_reopening_message() {
        let conn = assistant_completion_test_conn();
        let attachments_dir = std::env::temp_dir();
        let tracker = AssistantTextTracker::new(false, "thread", "late-usage-msg", "turn");
        tracker.push_chunk("Settled answer.", "2026-01-01T00:00:00.000Z", 811);
        tracker.flush_pending_with_conn(&conn);
        assert!(tracker.finish_with_conn(&conn, &attachments_dir).unwrap());
        let settled_messages = message_sent_payloads(&conn);
        let settled_row = message_row(&conn, "late-usage-msg").unwrap();
        let activities_before = activity_event_count(&conn);
        let usage_events_before = event_count(&conn, "thread.token-usage.updated");

        let update = json!({
            "sessionUpdate": "usage_update",
            "size": 1_000,
            "used": 400,
        });
        assert!(apply_late_acp_update(
            &conn,
            "thread",
            &tracker,
            "cursor",
            "late-usage-session",
            Some("gen-late-usage"),
            None,
            &update,
            812,
        ));
        let rows = context_window_rows(&conn);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0.as_deref(), Some("turn"));
        assert_eq!(rows[0].1["usedTokens"], json!(400));
        assert_eq!(rows[0].1["usedPercent"], json!(40.0));
        assert_eq!(rows[0].1["provider"], json!("cursor"));
        assert_eq!(rows[0].1["usageSessionId"], json!("late-usage-session"));
        assert_eq!(activity_event_count(&conn), activities_before + 1);
        assert_eq!(
            event_count(&conn, "thread.token-usage.updated"),
            usage_events_before + 1
        );

        // Duplicate late usage preserves the settled message and projection
        // activity while still journaling the runtime usage event.
        assert!(apply_late_acp_update(
            &conn,
            "thread",
            &tracker,
            "cursor",
            "late-usage-session",
            Some("gen-late-usage"),
            None,
            &update,
            813,
        ));
        assert_eq!(context_window_rows(&conn).len(), 1);
        assert_eq!(activity_event_count(&conn), activities_before + 1);
        assert_eq!(
            event_count(&conn, "thread.token-usage.updated"),
            usage_events_before + 2
        );
        assert_eq!(message_sent_payloads(&conn), settled_messages);
        assert_eq!(message_row(&conn, "late-usage-msg").unwrap(), settled_row);
    }

    #[test]
    fn acp_usage_session_id_is_omitted_for_non_cursor_acp_providers() {
        let conn = assistant_completion_test_conn();
        let update = json!({"sessionUpdate": "usage_update", "size": 1_000, "used": 400});
        assert!(
            apply_acp_usage_update(
                &conn,
                "thread",
                "turn-antigravity",
                "antigravity",
                "native-session",
                Some("generation-after-restart"),
                &update,
                None,
                true,
            )
            .unwrap()
        );
        let rows = context_window_rows(&conn);
        assert!(rows.last().unwrap().1.get("usageSessionId").is_none());
        assert!(
            apply_acp_usage_update(
                &conn,
                "thread",
                "turn-cursor",
                "cursor",
                "native-session",
                Some("generation-after-restart"),
                &update,
                None,
                true,
            )
            .unwrap()
        );
        let rows = context_window_rows(&conn);
        assert_eq!(rows.last().unwrap().1["usageSessionId"], json!("native-session"));
        TURN_USAGE.lock().unwrap().remove("turn-antigravity");
        TURN_USAGE.lock().unwrap().remove("turn-cursor");
    }

    #[test]
    fn acp_session_cost_carries_forward_and_ignores_non_usd_updates() {
        let conn = assistant_completion_test_conn();
        let turn = "turn-cost-carry";
        let generation = "gen-cost";
        let paid = json!({
            "sessionUpdate": "usage_update",
            "size": 1_000,
            "used": 100,
            "cost": {"amount": 0.2, "currency": "USD"},
        });
        assert!(
            apply_acp_usage_update(
                &conn,
                "thread",
                turn,
                "cursor",
                "cost-session",
                Some(generation),
                &paid,
                None,
                true,
            )
            .unwrap()
        );
        assert_eq!(
            acp_session_cost_usd(&conn, "thread", "cost-session", Some(generation)),
            Some(0.2)
        );

        let carried = json!({"sessionUpdate": "usage_update", "size": 1_000, "used": 200});
        let carried_raw = json!({"sessionId": "cost-session", "update": carried});
        assert!(
            apply_acp_usage_update(
                &conn,
                "thread",
                turn,
                "cursor",
                "cost-session",
                Some(generation),
                &carried,
                Some(&carried_raw),
                true,
            )
            .unwrap()
        );
        assert_eq!(
            acp_session_cost_usd(&conn, "thread", "cost-session", Some(generation)),
            Some(0.2)
        );

        // Non-USD and negative costs are ignored, not treated as a reset.
        let eur = json!({
            "sessionUpdate": "usage_update",
            "size": 1_000,
            "used": 300,
            "cost": {"amount": 99, "currency": "EUR"},
        });
        assert!(
            apply_acp_usage_update(
                &conn,
                "thread",
                turn,
                "cursor",
                "cost-session",
                Some(generation),
                &eur,
                None,
                true,
            )
            .unwrap()
        );
        let negative = json!({
            "sessionUpdate": "usage_update",
            "size": 1_000,
            "used": 400,
            "cost": {"amount": -1, "currency": "USD"},
        });
        assert!(
            apply_acp_usage_update(
                &conn,
                "thread",
                turn,
                "cursor",
                "cost-session",
                Some(generation),
                &negative,
                None,
                true,
            )
            .unwrap()
        );
        assert_eq!(
            acp_session_cost_usd(&conn, "thread", "cost-session", Some(generation)),
            Some(0.2)
        );

        // A late update can advance the session cost, and a cost-less late
        // update keeps it.
        let tracker = AssistantTextTracker::new(false, "thread", "cost-msg", "turn");
        let late_cost = json!({
            "sessionUpdate": "usage_update",
            "size": 1_000,
            "used": 500,
            "cost": {"amount": 0.45, "currency": "USD"},
        });
        assert!(apply_late_acp_update(
            &conn,
            "thread",
            &tracker,
            "cursor",
            "cost-session",
            Some(generation),
            None,
            &late_cost,
            901,
        ));
        assert_eq!(
            acp_session_cost_usd(&conn, "thread", "cost-session", Some(generation)),
            Some(0.45)
        );
        let late_no_cost = json!({"sessionUpdate": "usage_update", "size": 1_000, "used": 600});
        assert!(apply_late_acp_update(
            &conn,
            "thread",
            &tracker,
            "cursor",
            "cost-session",
            Some(generation),
            None,
            &late_no_cost,
            902,
        ));
        assert_eq!(
            acp_session_cost_usd(&conn, "thread", "cost-session", Some(generation)),
            Some(0.45)
        );

        // A fresh lifecycle generation starts without the old session total.
        let fresh = json!({"sessionUpdate": "usage_update", "size": 1_000, "used": 700});
        assert!(
            apply_acp_usage_update(
                &conn,
                "thread",
                "turn-cost-fresh",
                "cursor",
                "cost-session",
                Some("gen-fresh"),
                &fresh,
                None,
                true,
            )
            .unwrap()
        );
        assert_eq!(
            acp_session_cost_usd(&conn, "thread", "cost-session", Some("gen-fresh")),
            None
        );
        TURN_USAGE.lock().unwrap().remove(turn);
        TURN_USAGE.lock().unwrap().remove("turn-cost-fresh");
    }

    #[test]
    fn acp_turn_completed_activity_preserves_cumulative_session_cost() {
        let conn = assistant_completion_test_conn();
        crate::claude_runner::write_turn_completed_activity(
            &conn,
            "thread",
            "turn-cost-done",
            "completed",
            "cursor",
            Some(&json!({"usage": {"usedTokens": 10}, "cumulativeCostUsd": 0.45})),
            None,
        );
        let payload: String = conn
            .query_row(
                "SELECT payload_json FROM projection_thread_activities \
                 WHERE thread_id = 'thread' AND kind = 'turn.completed' \
                 ORDER BY rowid DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let payload: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(payload["provider"], json!("cursor"));
        assert_eq!(payload["cumulativeCostUsd"], json!(0.45));
        assert!(payload.get("totalCostUsd").is_none());
    }

    #[test]
    fn cursor_prompt_usage_snapshot_matches_upstream_contract() {
        assert_eq!(
            acp_prompt_usage_snapshot(
                &json!({
                    "totalTokens": 1_234.9,
                    "inputTokens": 900.2,
                    "outputTokens": 200.8,
                    "thoughtTokens": 100.4,
                    "cachedReadTokens": 30.6,
                    "cachedWriteTokens": 3.2,
                }),
                None,
            ),
            Some(json!({
                "usedTokens": 0,
                "totalProcessedTokens": 1_234,
                "inputTokens": 900,
                "outputTokens": 200,
                "reasoningOutputTokens": 100,
                "cachedInputTokens": 30,
                "cacheCreationInputTokens": 3,
            }))
        );

        assert_eq!(acp_prompt_usage_snapshot(&Value::Null, None), None);
        assert_eq!(acp_prompt_usage_snapshot(&json!({}), None), None);
        assert_eq!(
            acp_prompt_usage_snapshot(&json!({"totalTokens": -1}), None),
            None
        );
        assert_eq!(
            acp_prompt_usage_snapshot(&json!({"totalTokens": "10"}), None),
            None
        );
        assert_eq!(
            acp_prompt_usage_snapshot(
                &json!({"totalTokens": 10, "inputTokens": -1, "outputTokens": 2}),
                None,
            ),
            Some(json!({
                "usedTokens": 0,
                "totalProcessedTokens": 10,
                "outputTokens": 2,
            }))
        );

        let preserved = acp_prompt_usage_snapshot(
            &json!({"totalTokens": 400, "inputTokens": 350, "outputTokens": 50}),
            Some(&json!({
                "usedTokens": 32_000,
                "usedPercent": 12.5,
                "maxTokens": 256_000,
                "compactsAutomatically": true,
            })),
        )
        .unwrap();
        assert_eq!(preserved["usedTokens"], json!(32_000));
        assert_eq!(preserved["usedPercent"], json!(12.5));
        assert_eq!(preserved["maxTokens"], json!(256_000));
        assert_eq!(preserved["compactsAutomatically"], json!(true));
        assert_eq!(preserved["totalProcessedTokens"], json!(400));
        assert_eq!(preserved["inputTokens"], json!(350));
        assert_eq!(preserved["outputTokens"], json!(50));
    }

    #[test]
    fn acp_prompt_usage_snapshot_persists_cursor_token_usage_event_and_activity() {
        let conn = assistant_completion_test_conn();
        let live = json!({
            "sessionUpdate": "usage_update",
            "size": 1_000,
            "used": 400,
        });
        apply_acp_usage_update(
            &conn,
            "thread",
            "turn-before",
            "cursor",
            "cursor-session",
            Some("gen-prompt-usage"),
            &live,
            None,
            true,
        )
        .unwrap();
        TURN_USAGE.lock().unwrap().remove("turn-before");

        let result = json!({
            "stopReason": "end_turn",
            "usage": {
                "totalTokens": 900,
                "inputTokens": 700,
                "outputTokens": 150,
                "thoughtTokens": 50,
                "cachedReadTokens": 20,
                "cachedWriteTokens": 5,
            },
        });
        let context =
            acp_latest_context_usage(&conn, "thread", "cursor-session", Some("gen-prompt-usage"))
                .expect("latest live context usage");
        assert_eq!(context["usedTokens"], json!(400));

        assert!(
            apply_acp_prompt_usage_snapshot(
                &conn,
                "thread",
                "turn-prompt-usage",
                "cursor",
                "cursor-session",
                Some("gen-prompt-usage"),
                &result,
                Some(&context),
            )
            .unwrap()
        );

        let rows = context_window_rows(&conn);
        assert_eq!(rows.len(), 2);
        let (turn_id, payload) = &rows[1];
        assert_eq!(turn_id.as_deref(), Some("turn-prompt-usage"));
        assert_eq!(payload["usedTokens"], json!(400));
        assert!((payload["usedPercent"].as_f64().unwrap() - 40.0).abs() < 1e-9);
        assert_eq!(payload["maxTokens"], json!(1_000));
        assert_eq!(payload["compactsAutomatically"], json!(true));
        assert_eq!(payload["totalProcessedTokens"], json!(900));
        assert_eq!(payload["inputTokens"], json!(700));
        assert_eq!(payload["outputTokens"], json!(150));
        assert_eq!(payload["reasoningOutputTokens"], json!(50));
        assert_eq!(payload["cachedInputTokens"], json!(20));
        assert_eq!(payload["cacheCreationInputTokens"], json!(5));
        assert_eq!(payload["provider"], json!("cursor"));
        assert_eq!(payload["usageSessionId"], json!("cursor-session"));
        assert!(payload.get("costAmount").is_none());
        assert_eq!(event_count(&conn, "thread.token-usage.updated"), 2);

        let raw: String = conn
            .query_row(
                "SELECT payload_json FROM orchestration_events \
                 WHERE event_type = 'thread.token-usage.updated' \
                 ORDER BY sequence DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let event: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(event["usage"]["totalProcessedTokens"], json!(900));
        assert_eq!(event["usage"]["usedTokens"], json!(400));
        assert_eq!(event["lifecycleGeneration"], json!("gen-prompt-usage"));
        assert_eq!(event["raw"]["source"], json!("acp.jsonrpc"));
        assert_eq!(event["raw"]["method"], json!("session/update"));
        assert_eq!(event["raw"]["payload"], result);

        // The prompt-usage snapshot is not itself context occupancy; the live
        // usage_update remains the latest context snapshot for this session.
        let still_context =
            acp_latest_context_usage(&conn, "thread", "cursor-session", Some("gen-prompt-usage"))
                .unwrap();
        assert_eq!(still_context["usedTokens"], json!(400));
        assert!(still_context.get("totalProcessedTokens").is_none());
        assert_eq!(
            acp_latest_context_usage(&conn, "thread", "cursor-session", Some("gen-other")),
            None
        );

        // Identical consecutive prompt snapshots keep the projected activity
        // deduped while still journaling the runtime usage event upstream.
        assert!(
            apply_acp_prompt_usage_snapshot(
                &conn,
                "thread",
                "turn-prompt-usage",
                "cursor",
                "cursor-session",
                Some("gen-prompt-usage"),
                &result,
                Some(&context),
            )
            .unwrap()
        );
        assert_eq!(context_window_rows(&conn).len(), 2);
        assert_eq!(event_count(&conn, "thread.token-usage.updated"), 3);
    }

    #[test]
    fn acp_prompt_usage_snapshot_ignores_malformed_and_non_cursor_usage() {
        let conn = assistant_completion_test_conn();

        let malformed = json!({"stopReason": "end_turn", "usage": {"totalTokens": -1}});
        assert!(
            !apply_acp_prompt_usage_snapshot(
                &conn,
                "thread",
                "turn-malformed-usage",
                "cursor",
                "cursor-session",
                Some("gen-malformed"),
                &malformed,
                None,
            )
            .unwrap()
        );
        assert_eq!(event_count(&conn, "thread.token-usage.updated"), 0);
        assert!(context_window_rows(&conn).is_empty());

        let missing_usage = json!({"stopReason": "end_turn"});
        assert!(
            !apply_acp_prompt_usage_snapshot(
                &conn,
                "thread",
                "turn-missing-usage",
                "cursor",
                "cursor-session",
                Some("gen-malformed"),
                &missing_usage,
                None,
            )
            .unwrap()
        );
        assert_eq!(event_count(&conn, "thread.token-usage.updated"), 0);

        // Non-Cursor ACP adapters never synthesize a token snapshot from the
        // cumulative PromptResponse usage.
        let valid = json!({
            "stopReason": "end_turn",
            "usage": {"totalTokens": 10, "inputTokens": -1, "outputTokens": 2},
        });
        assert!(
            !apply_acp_prompt_usage_snapshot(
                &conn,
                "thread",
                "turn-devin-usage",
                "devin",
                "devin-session",
                Some("gen-devin"),
                &valid,
                None,
            )
            .unwrap()
        );
        assert_eq!(event_count(&conn, "thread.token-usage.updated"), 0);
        assert!(context_window_rows(&conn).is_empty());

        // A zero total still produces a runtime usage snapshot, but it has no
        // projectable token signal unless live context occupancy is known.
        let zero = json!({"stopReason": "end_turn", "usage": {"totalTokens": 0}});
        assert!(
            apply_acp_prompt_usage_snapshot(
                &conn,
                "thread",
                "turn-zero-usage",
                "cursor",
                "cursor-session",
                Some("gen-malformed"),
                &zero,
                None,
            )
            .unwrap()
        );
        assert_eq!(event_count(&conn, "thread.token-usage.updated"), 1);
        assert!(context_window_rows(&conn).is_empty());
        let raw: String = conn
            .query_row(
                "SELECT payload_json FROM orchestration_events \
                 WHERE event_type = 'thread.token-usage.updated' \
                 ORDER BY sequence DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let event: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            event["usage"],
            json!({"usedTokens": 0, "totalProcessedTokens": 0})
        );
    }

    #[test]
    fn acp_turn_completed_usage_maps_prompt_response_fields() {
        assert_eq!(acp_turn_completed_usage(&Value::Null, None, None), None);
        assert_eq!(
            acp_turn_completed_usage(&json!(0), None, None),
            None
        );
        let usage = json!({
            "totalTokens": 42,
            "inputTokens": 30,
            "outputTokens": 12,
        });
        assert_eq!(
            acp_turn_completed_usage(&usage, None, Some(0.45)),
            Some(json!({
                "usage": usage,
                "cumulativeCostUsd": 0.45,
            }))
        );
        // JS object truthiness preserves a present but partial/malformed raw
        // usage object on turn.completed even when it cannot be projected.
        assert_eq!(
            acp_turn_completed_usage(&json!({}), None, None),
            Some(json!({"usage": {}}))
        );
        assert_eq!(
            acp_turn_completed_usage(&json!({"totalTokens": -1}), None, None),
            Some(json!({"usage": {"totalTokens": -1}}))
        );
        let model_usage = json!({"gemini": {"totalTokens": 54}});
        assert_eq!(
            acp_turn_completed_usage(&Value::Null, Some(&model_usage), None),
            Some(json!({"modelUsage": model_usage}))
        );

        let conn = assistant_completion_test_conn();
        let activity_usage =
            acp_turn_completed_usage(&usage, None, Some(0.45)).unwrap();
        crate::claude_runner::write_turn_completed_activity(
            &conn,
            "thread",
            "turn-prompt-completed",
            "completed",
            "cursor",
            Some(&activity_usage),
            None,
        );
        let payload: String = conn
            .query_row(
                "SELECT payload_json FROM projection_thread_activities \
                 WHERE thread_id = 'thread' AND kind = 'turn.completed' \
                 ORDER BY rowid DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let payload: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(payload["usage"], usage);
        assert_eq!(payload["cumulativeCostUsd"], json!(0.45));
    }
}
