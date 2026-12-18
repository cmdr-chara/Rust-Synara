//! `terminal.*` — native PTY sessions owned by this server.
//!
//! Sessions live keyed by `threadId:terminalId`. Each spawns the user's
//! login shell in a pty (portable-pty), drains output into a bounded history
//! and broadcasts the `TerminalEvent` union on a global channel that
//! `terminal.subscribeEvents` replays to subscribers.

use base64::Engine as _;
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use sysinfo::System;
use tokio::sync::broadcast;

use crate::todo::WsErr;

const DEFAULT_TERMINAL_ID: &str = "default";
const DEFAULT_OPEN_COLS: u16 = 120;
const DEFAULT_OPEN_ROWS: u16 = 30;
const MIN_COLS: u16 = 20;
const MAX_COLS: u16 = 2000;
const MIN_ROWS: u16 = 5;
const MAX_ROWS: u16 = 1000;
const WRITE_MAX: usize = 65_536;
const HISTORY_MAX: usize = 1_048_576;
const EVENT_BUFFER: usize = 256;
const ACK_MAX: u64 = 8_388_608;
const OUTPUT_ACK_HIGH_WATERMARK: u64 = 100_000;
const OUTPUT_ACK_LOW_WATERMARK: u64 = 5_000;
const OUTPUT_ACK_RESUME_TIMEOUT: Duration = Duration::from_secs(10);
const OUTPUT_BATCH_MAX_BYTES: usize = 131_072;
const OUTPUT_BATCH_MAX_LATENCY: Duration = Duration::from_millis(16);
const OUTPUT_BUFFER_HIGH_WATERMARK: usize = 1_048_576;
const PROVIDER_INPUT_ACTIVITY_GRACE_MS: u64 = 120_000;
const PROVIDER_OUTPUT_ACTIVITY_GRACE_MS: u64 = 30_000;
const SYNARA_TERMINAL_CLI_KIND_ENV_KEY: &str = "SYNARA_TERMINAL_CLI_KIND";
const TERMINAL_ENV_BLOCKLIST: &[&str] = &[
    "PORT",
    "ELECTRON_RENDERER_PORT",
    "ELECTRON_RUN_AS_NODE",
    "TERM",
    "TERMINFO",
    "TERMINFO_DIRS",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "TERM_SESSION_ID",
    "NO_COLOR",
    "FORCE_COLOR",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "COLORFGBG",
    "COLORTERM",
    "GHOSTTY_RESOURCES_DIR",
    "GHOSTTY_BIN_DIR",
    "ITERM_PROFILE",
    "ITERM_SESSION_ID",
    "KITTY_WINDOW_ID",
    "KITTY_PID",
    "KITTY_INSTALLATION_DIR",
    "WEZTERM_EXECUTABLE",
    "WEZTERM_CONFIG_FILE",
    "WEZTERM_PANE",
    "WEZTERM_UNIX_SOCKET",
    "ALACRITTY_SOCKET",
    "ALACRITTY_WINDOW_ID",
];

/// Lifecycle cleanup: close every terminal session a thread owns. Deletion
/// never leaves the shell processes behind; history cleanup follows the same
/// path as an explicit `terminal.close` without the idle guard.
pub(crate) fn close_thread_sessions(thread_id: &str) {
    let lock = terminal_thread_lock(thread_id);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    close_thread_sessions_for_thread(thread_id, false);
}

/// Retire a session and release its PTY tree. Mirrors an explicit
/// `terminal.close` so a batcher/reader never keeps emitting after removal.
fn retire_session(session: &Arc<Session>, delete_history: bool) {
    session.retired.store(true, Ordering::Relaxed);
    session.output_ack_paused.store(false, Ordering::Relaxed);
    session.output_ack_sync.1.notify_all();
    session.output_batch.1.notify_all();
    {
        let mut gate = session
            .startup_input
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        gate.awaiting_cursor_handshake = false;
        gate.pending.clear();
    }
    if *session.status.lock().unwrap_or_else(|e| e.into_inner()) == "running" {
        terminate_process_tree(session);
    }
    for _ in 0..100 {
        if session.output_batcher_done.load(Ordering::Relaxed) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if delete_history {
        delete_persisted_history(&session.thread_id, &session.terminal_id);
        session
            .history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset();
    } else {
        let history = {
            let mut history = session
                .history
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            history.to_string()
        };
        let _ = persist_history_now(&session.thread_id, &session.terminal_id, history);
    }
    release_persisted_history_cache(&session.thread_id, &session.terminal_id);
}

const MAX_RETAINED_INACTIVE_SESSIONS: usize = 128;

fn evict_inactive_sessions_if_needed() {
    let mut inactive: Vec<(String, String, Arc<Session>)> = STORE
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(_, session)| {
            *session.status.lock().unwrap_or_else(|e| e.into_inner()) != "running"
                // Provider-auth sessions are never evicted: upstream keeps the
                // finished login so a reconnect can show its outcome.
                && session.provider_auth_instance_id.is_none()
        })
        .map(|(key, session)| {
            (
                key.clone(),
                session
                    .updated_at
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
                Arc::clone(session),
            )
        })
        .collect();
    if inactive.len() <= MAX_RETAINED_INACTIVE_SESSIONS {
        return;
    }
    inactive.sort_by(|left, right| {
        left.1
            .cmp(&right.1)
            .then_with(|| left.2.thread_id.cmp(&right.2.thread_id))
            .then_with(|| left.2.terminal_id.cmp(&right.2.terminal_id))
    });
    let to_evict = inactive.len() - MAX_RETAINED_INACTIVE_SESSIONS;
    for (key, _, session) in inactive.into_iter().take(to_evict) {
        let removed = STORE
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        if let Some(session) = removed {
            retire_session(&session, false);
        } else {
            drop(session);
        }
    }
}

/// Insert a session under its key, retiring whatever occupied it first. The map
/// guard is dropped before the old session's locks are touched.
fn store_session(session: Arc<Session>) {
    let old = STORE
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(session.key(), Arc::clone(&session));
    if let Some(old) = old {
        retire_session(&old, false);
    }
    evict_inactive_sessions_if_needed();
}

/// Stop and remove the previous occupant before starting its replacement.
/// Upstream `startSession` calls `stopProcess` before it attempts the new PTY;
/// replacing only after a successful spawn would leave the two shells live at
/// the same time and, on spawn failure, would wrongly preserve the old one.
fn retire_stored_session(key: &str) {
    let old = STORE
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(key);
    if let Some(old) = old {
        retire_session(&old, false);
    }
}

/// Upstream `startSession` swallows a spawn failure: the session stays
/// registered with `status: "error"`, no pid and no process, and an `error`
/// event is published. Registration lands before the event so a subscriber that
/// receives it already observes the error snapshot.
fn register_start_failure(
    thread_id: &str,
    terminal_id: &str,
    cwd: &str,
    cols: u16,
    rows: u16,
    env: &[(String, String)],
    stream_output: bool,
    initial_history: &str,
    error: &WsErr,
    auth_instance_id: Option<&str>,
) -> Arc<Session> {
    let session = Session::errored(
        thread_id,
        terminal_id,
        cwd,
        cols,
        rows,
        env,
        stream_output,
        initial_history,
        auth_instance_id,
    );
    *session
        .detected_cli_kind
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
    session
        .provider_descendant_observed
        .store(false, Ordering::Relaxed);
    session
        .has_running_subprocess
        .store(false, Ordering::Relaxed);
    session
        .managed_agent_running
        .store(false, Ordering::Relaxed);
    *session
        .managed_agent_state
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
    session
        .managed_agent_observed
        .store(false, Ordering::Relaxed);
    store_session(Arc::clone(&session));
    emit_start_error(thread_id, terminal_id, error);
    session
}

/// Upstream `closeThreadSessions`: close every session for the thread. The
/// explicit-id form stays a single-session operation; this one is the
/// no-`terminalId` shape and has no idle guard (the caller validates that).
fn close_thread_sessions_for_thread(thread_id: &str, delete_history: bool) {
    let prefix = format!("{thread_id}\0");
    let keys: Vec<String> = STORE
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .keys()
        .filter(|k| k.starts_with(&prefix))
        .cloned()
        .collect();
    for key in keys {
        if let Some(session) = STORE
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key)
        {
            retire_session(&session, delete_history);
        }
    }
    if delete_history {
        delete_all_persisted_history_for_thread(thread_id);
    }
}

fn opened_at_or_before(last_opened_at: &str, cutoff_ms: i64) -> bool {
    crate::orchestration_engine::iso_ms(last_opened_at)
        .is_some_and(|opened_ms| opened_ms <= cutoff_ms)
}

/// Archive cleanup fence: close terminal sessions for the thread that were last
/// opened at or before the archive event, preserving a newer restored session.
pub(crate) fn close_thread_sessions_opened_at_or_before(
    thread_id: &str,
    opened_at_before: &str,
) -> Result<(), WsErr> {
    let cutoff_ms = crate::orchestration_engine::iso_ms(opened_at_before).ok_or_else(|| {
        WsErr(
            format!("Invalid terminal archive fence timestamp: {opened_at_before}"),
            None,
        )
    })?;
    let thread_lock = terminal_thread_lock(thread_id);
    let _thread_guard = thread_lock.lock().unwrap_or_else(|e| e.into_inner());
    let prefix = format!("{thread_id}\0");
    let keys: Vec<String> = STORE
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(key, session)| {
            key.starts_with(&prefix)
                && opened_at_or_before(
                    &session
                        .last_opened_at
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()),
                    cutoff_ms,
                )
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in keys {
        if let Some(session) = STORE
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key)
        {
            retire_session(&session, false);
        }
    }
    Ok(())
}

fn now_iso() -> String {
    crate::todo::iso_now_ms()
}
fn terminal_mirror(cols: u16, rows: u16) -> vt100::Parser {
    vt100::Parser::new(
        std::num::NonZeroU16::new(rows).unwrap_or(std::num::NonZeroU16::MIN),
        std::num::NonZeroU16::new(cols).unwrap_or(std::num::NonZeroU16::MIN),
        5_000,
    )
}

pub struct Session {
    thread_id: String,
    terminal_id: String,
    cwd: Mutex<String>,
    #[cfg_attr(not(test), allow(dead_code))]
    env: Mutex<Vec<(String, String)>>,
    cols: Mutex<u16>,
    rows: Mutex<u16>,
    // A session that never spawned keeps these empty. Upstream registers such a
    // session with `status: "error"` so snapshots, close and restart all keep
    // working; only a live PTY has a master, writer and child.
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    child: Mutex<Option<Box<dyn portable_pty::Child + Send>>>,
    startup_input: Mutex<StartupInputGate>,
    pid: u32,
    history: Mutex<TerminalHistoryBuffer>,
    pending_history_control_sequence: Mutex<String>,
    status: Mutex<&'static str>,
    exit: Mutex<(Option<i64>, Option<i64>)>,
    stream_output: AtomicBool,
    provider_auth_instance_id: Option<String>,
    retired: AtomicBool,
    output_unacked_bytes: AtomicU64,
    output_ack_paused: AtomicBool,
    output_ack_sync: (Mutex<()>, Condvar),
    output_batch: (Mutex<OutputBatch>, Condvar),
    output_seq: AtomicU64,
    output_reader_closed: AtomicBool,
    output_batcher_done: AtomicBool,
    terminal_mirror: Mutex<vt100::Parser>,
    mode_replay_tracker: Mutex<ModeReplayTracker>,
    has_running_subprocess: AtomicBool,
    activity_lock: Mutex<()>,
    managed_agent_running: AtomicBool,
    managed_agent_state: Mutex<Option<&'static str>>,
    managed_agent_observed: AtomicBool,
    pending_input_buffer: Mutex<String>,
    detected_cli_kind: Mutex<Option<&'static str>>,
    provider_descendant_observed: AtomicBool,
    last_input_ms: AtomicU64,
    last_output_ms: AtomicU64,
    last_output_signature: Mutex<String>,
    updated_at: Mutex<String>,
    last_opened_at: Mutex<String>,
}

impl Session {
    fn key(&self) -> String {
        terminal_session_map_key(&self.thread_id, &self.terminal_id)
    }

    /// A registered session whose initial (or restarting) spawn failed. Upstream
    /// keeps the entry in the manager with `status: "error"`, a null pid and no
    /// process so a later open/restart can retry it and close can retire it.
    fn errored(
        thread_id: &str,
        terminal_id: &str,
        cwd: &str,
        cols: u16,
        rows: u16,
        env: &[(String, String)],
        stream_output: bool,
        initial_history: &str,
        auth_instance_id: Option<&str>,
    ) -> Arc<Session> {
        Arc::new(Session {
            thread_id: thread_id.to_string(),
            terminal_id: terminal_id.to_string(),
            cwd: Mutex::new(cwd.to_string()),
            env: Mutex::new(env.to_vec()),
            cols: Mutex::new(cols),
            rows: Mutex::new(rows),
            master: Mutex::new(None),
            writer: Mutex::new(None),
            child: Mutex::new(None),
            startup_input: Mutex::new(StartupInputGate::default()),
            pid: 0,
            history: Mutex::new(TerminalHistoryBuffer::from_string(
                initial_history,
                HISTORY_LINE_MAX,
                HISTORY_MAX,
            )),
            pending_history_control_sequence: Mutex::new(String::new()),
            status: Mutex::new("error"),
            exit: Mutex::new((None, None)),
            stream_output: AtomicBool::new(stream_output),
            provider_auth_instance_id: auth_instance_id.map(str::to_string),
            retired: AtomicBool::new(false),
            output_unacked_bytes: AtomicU64::new(0),
            output_ack_paused: AtomicBool::new(false),
            output_ack_sync: (Mutex::new(()), Condvar::new()),
            output_batch: (Mutex::new(OutputBatch::default()), Condvar::new()),
            output_seq: AtomicU64::new(0),
            output_reader_closed: AtomicBool::new(true),
            output_batcher_done: AtomicBool::new(true),
            terminal_mirror: Mutex::new(terminal_mirror(cols, rows)),
            mode_replay_tracker: Mutex::new(ModeReplayTracker::default()),
            has_running_subprocess: AtomicBool::new(false),
            activity_lock: Mutex::new(()),
            managed_agent_running: AtomicBool::new(false),
            managed_agent_state: Mutex::new(None),
            managed_agent_observed: AtomicBool::new(false),
            pending_input_buffer: Mutex::new(String::new()),
            detected_cli_kind: Mutex::new(terminal_cli_kind_from_runtime_env(env)),
            provider_descendant_observed: AtomicBool::new(false),
            last_input_ms: AtomicU64::new(0),
            last_output_ms: AtomicU64::new(0),
            last_output_signature: Mutex::new(String::new()),
            updated_at: Mutex::new(now_iso()),
            last_opened_at: Mutex::new(crate::todo::iso_now_ms()),
        })
    }

    fn snapshot(&self) -> Value {
        // Output processing is serialized by this lock. Holding it here makes
        // `history` and `outputSeq` one consistent restore point for renderer
        // reattach/reconnect reconciliation.
        let _output_guard = self.output_batch.0.lock().unwrap_or_else(|e| e.into_inner());
        let status = *self.status.lock().unwrap_or_else(|e| e.into_inner());
        let (code, signal) = *self.exit.lock().unwrap_or_else(|e| e.into_inner());
        let history = {
            let mut history = self.history.lock().unwrap_or_else(|e| e.into_inner());
            history.to_string()
        };
        let mut snapshot = json!({
            "threadId": self.thread_id,
            "terminalId": self.terminal_id,
            "cwd": self.cwd.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            "status": status,
            "pid": if matches!(status, "exited" | "error") { Value::Null } else { json!(self.pid) },
            "history": history,
            "outputSeq": self.output_seq.load(Ordering::Relaxed),
            "exitCode": code.map(Value::from).unwrap_or(Value::Null),
            "exitSignal": signal.map(Value::from).unwrap_or(Value::Null),
            "updatedAt": self.updated_at.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        });
        if status == "running" {
            let replay_preamble = self
                .mode_replay_tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .build_preamble();
            if !replay_preamble.is_empty() {
                snapshot["replayPreamble"] = Value::String(replay_preamble);
            }
        }
        snapshot
    }

    fn emit(&self, event: Value) {
        if self.retired.load(Ordering::Relaxed) {
            return;
        }
        *self.updated_at.lock().unwrap_or_else(|e| e.into_inner()) = now_iso();
        emit_session_event(&self.thread_id, &self.terminal_id, event);
    }
}

pub struct Store {
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    events: broadcast::Sender<Value>,
}

static STORE: LazyLock<Store> = LazyLock::new(|| {
    let (events, _) = broadcast::channel(EVENT_BUFFER);
    Store {
        sessions: Mutex::new(HashMap::new()),
        events,
    }
});

static THREAD_LOCKS: LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn terminal_thread_lock(thread_id: &str) -> Arc<Mutex<()>> {
    THREAD_LOCKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(thread_id.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn emit(event: Value) {
    let _ = STORE.events.send(event);
}

fn emit_session_event(thread_id: &str, terminal_id: &str, mut event: Value) {
    let Some(obj) = event.as_object_mut() else {
        return;
    };
    obj.insert("threadId".into(), json!(thread_id));
    obj.insert("terminalId".into(), json!(terminal_id));
    obj.insert("createdAt".into(), json!(now_iso()));
    emit(event);
}

fn emit_start_error(thread_id: &str, terminal_id: &str, error: &WsErr) {
    let message = if error.0.trim().is_empty() {
        "terminal start failed".to_string()
    } else {
        error.0.clone()
    };
    emit_session_event(
        thread_id,
        terminal_id,
        json!({"type": "error", "message": message}),
    );
}

fn terminal_session_map_key(thread_id: &str, terminal_id: &str) -> String {
    format!("{thread_id}\0{terminal_id}")
}

pub fn subscribe() -> broadcast::Receiver<Value> {
    STORE.events.subscribe()
}

#[cfg(test)]
pub(crate) fn test_session_probe(thread_id: &str, terminal_id: &str) -> Option<Value> {
    let key = terminal_session_map_key(&thread_id, &terminal_id);
    let session = STORE
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned()?;
    let mut snapshot = session.snapshot();
    if let Some(object) = snapshot.as_object_mut() {
        object.insert(
            "cols".into(),
            json!(*session.cols.lock().unwrap_or_else(|e| e.into_inner())),
        );
        object.insert(
            "rows".into(),
            json!(*session.rows.lock().unwrap_or_else(|e| e.into_inner())),
        );
        object.insert(
            "streamOutput".into(),
            json!(session.stream_output.load(Ordering::Relaxed)),
        );
    }
    Some(snapshot)
}

#[cfg(test)]
pub(crate) fn test_session_env_probe(
    thread_id: &str,
    terminal_id: &str,
) -> Option<Vec<(String, String)>> {
    let key = terminal_session_map_key(&thread_id, &terminal_id);
    let session = STORE
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned()?;
    Some(
        session
            .env
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone(),
    )
}

fn string_field<'a>(payload: &'a Value, key: &str) -> Result<&'a str, WsErr> {
    payload
        .get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| WsErr(format!("{key} is required"), Some("VALIDATION")))
}

/// Any non-empty `terminalId`, valid length or not. `close` uses this to keep
/// an explicit (even malformed) id a per-session operation rather than turning
/// it into a thread-wide close.
fn present_terminal_id(payload: &Value) -> Option<&str> {
    payload
        .get("terminalId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
}

fn explicit_terminal_id(payload: &Value) -> Option<&str> {
    present_terminal_id(payload).filter(|s| s.len() <= 128)
}

fn session_key(payload: &Value) -> Result<(String, String), WsErr> {
    let thread_id = string_field(payload, "threadId")?.to_string();
    let terminal_id = explicit_terminal_id(payload)
        .unwrap_or(DEFAULT_TERMINAL_ID)
        .to_string();
    Ok((thread_id, terminal_id))
}

fn find_session(payload: &Value) -> Result<Arc<Session>, WsErr> {
    let (thread_id, terminal_id) = session_key(payload)?;
    let key = terminal_session_map_key(&thread_id, &terminal_id);
    STORE
        .sessions
        .lock()
        .unwrap()
        .get(&key)
        .cloned()
        .ok_or_else(|| WsErr(format!("Unknown terminal: {key}"), Some("NOT_FOUND")))
}

fn dim(payload: &Value, key: &str, min: u16, max: u16, default: u16) -> Result<u16, WsErr> {
    match payload.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|v| u16::try_from(v).ok())
            .filter(|v| *v >= min && *v <= max)
            .ok_or_else(|| {
                WsErr(
                    format!("{key} must be an integer between {min} and {max}"),
                    Some("VALIDATION"),
                )
            }),
        Some(_) => Err(WsErr(
            format!("{key} must be an integer"),
            Some("VALIDATION"),
        )),
    }
}

fn required_dim(payload: &Value, key: &str, min: u16, max: u16) -> Result<u16, WsErr> {
    if matches!(payload.get(key), None | Some(Value::Null)) {
        return Err(WsErr(format!("{key} is required"), Some("VALIDATION")));
    }
    dim(payload, key, min, max, min)
}

fn validate_cwd(cwd: &str) -> Result<(), WsErr> {
    match std::fs::metadata(cwd) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(WsErr(
            format!("Terminal cwd is not a directory: {cwd}"),
            Some("VALIDATION"),
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(WsErr(
            format!("Terminal cwd does not exist: {cwd}"),
            Some("VALIDATION"),
        )),
        Err(error) => Err(WsErr(
            format!("Terminal cwd cannot be accessed: {cwd}: {error}"),
            Some("VALIDATION"),
        )),
    }
}

fn env_pairs(payload: &Value) -> Vec<(String, String)> {
    payload
        .get("env")
        .and_then(|v| v.as_object())
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

fn normalized_runtime_env(mut env: Vec<(String, String)>) -> Vec<(String, String)> {
    env.sort_by(|(left, _), (right, _)| left.cmp(right));
    env
}

fn terminal_runtime_env(payload: &Value) -> Vec<(String, String)> {
    normalized_runtime_env(env_pairs(payload))
}

fn terminal_cli_kind_from_value(value: &str) -> Option<&'static str> {
    match value.trim().to_lowercase().as_str() {
        "codex" => Some("codex"),
        "claude" => Some("claude"),
        "antigravity" => Some("antigravity"),
        _ => None,
    }
}

fn terminal_cli_kind_from_runtime_env(env: &[(String, String)]) -> Option<&'static str> {
    env.iter()
        .find(|(key, _)| key == SYNARA_TERMINAL_CLI_KIND_ENV_KEY)
        .and_then(|(_, value)| terminal_cli_kind_from_value(value))
}

fn should_exclude_terminal_env_key(key: &str) -> bool {
    let normalized = key.to_uppercase();
    if normalized.starts_with("SYNARA_") || normalized.starts_with("VITE_") {
        return true;
    }
    TERMINAL_ENV_BLOCKLIST.contains(&normalized.as_str())
}

fn terminal_spawn_term(windows: bool) -> &'static str {
    if windows { "xterm-color" } else { "xterm-256color" }
}

fn set_spawn_env_value(
    entries: &mut Vec<(String, String)>,
    key: &str,
    value: &str,
    windows: bool,
) {
    let existing = entries.iter_mut().find(|(candidate, _)| {
        if windows {
            candidate.eq_ignore_ascii_case(key)
        } else {
            candidate == key
        }
    });
    if let Some((_, existing_value)) = existing {
        *existing_value = value.to_string();
        return;
    }
    entries.push((key.to_string(), value.to_string()));
}

fn terminal_spawn_env(
    base_env: &[(String, String)],
    runtime_env: &[(String, String)],
    terminal_id: &str,
    windows: bool,
) -> Vec<(String, String)> {
    let mut spawn_env = Vec::new();
    for (key, value) in base_env {
        if should_exclude_terminal_env_key(key) {
            continue;
        }
        set_spawn_env_value(&mut spawn_env, key, value, windows);
    }
    set_spawn_env_value(
        &mut spawn_env,
        "TERM",
        terminal_spawn_term(windows),
        windows,
    );
    set_spawn_env_value(&mut spawn_env, "COLORTERM", "truecolor", windows);
    set_spawn_env_value(
        &mut spawn_env,
        "SYNARA_TERMINAL_ID",
        terminal_id,
        windows,
    );
    for (key, value) in runtime_env {
        set_spawn_env_value(&mut spawn_env, key, value, windows);
    }
    spawn_env
}

fn shell_requires_cursor_handshake(shell: &str, windows: bool) -> bool {
    if !windows {
        return false;
    }
    let trimmed = shell.trim().trim_matches('"');
    let name = trimmed
        .rsplit(|c| c == '/' || c == '\\')
        .next()
        .unwrap_or(trimmed);
    name.eq_ignore_ascii_case("powershell.exe")
        || name.eq_ignore_ascii_case("powershell")
        || name.eq_ignore_ascii_case("pwsh.exe")
        || name.eq_ignore_ascii_case("pwsh")
}

#[derive(Default)]
struct StartupInputGate {
    awaiting_cursor_handshake: bool,
    pending: Vec<u8>,
}

fn gated_input_write(
    writer: &mut dyn Write,
    gate: &Mutex<StartupInputGate>,
    data: &[u8],
) -> std::io::Result<()> {
    {
        let mut gate = gate.lock().unwrap_or_else(|e| e.into_inner());
        if gate.awaiting_cursor_handshake {
            gate.pending.extend_from_slice(data);
            return Ok(());
        }
    }
    writer.write_all(data)?;
    writer.flush()
}

fn complete_cursor_handshake_write(
    writer: &mut dyn Write,
    gate: &Mutex<StartupInputGate>,
    response: &[u8],
) -> std::io::Result<()> {
    let pending = {
        let mut gate = gate.lock().unwrap_or_else(|e| e.into_inner());
        gate.awaiting_cursor_handshake = false;
        std::mem::take(&mut gate.pending)
    };
    writer.write_all(response)?;
    if !pending.is_empty() {
        writer.write_all(&pending)?;
    }
    writer.flush()
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ShellCandidate {
    shell: String,
    args: Vec<String>,
}

fn normalize_shell_command(value: Option<&str>, windows: bool) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    if windows {
        return Some(trimmed.to_string());
    }
    trimmed
        .split_whitespace()
        .next()
        .map(|token| token.trim_matches(|c| c == '\'' || c == '"').to_string())
        .filter(|token| !token.is_empty())
}

fn shell_candidate_from_command(command: Option<String>, windows: bool) -> Option<ShellCandidate> {
    let shell = command?;
    if shell.is_empty() {
        return None;
    }
    let shell_name = shell
        .rsplit(|c| c == '/' || c == '\\')
        .next()
        .unwrap_or(&shell)
        .to_ascii_lowercase();
    let args = if !windows && shell_name == "zsh" {
        vec!["-l".to_string(), "-o".to_string(), "nopromptsp".to_string()]
    } else {
        Vec::new()
    };
    Some(ShellCandidate { shell, args })
}

fn push_shell_candidate(candidates: &mut Vec<ShellCandidate>, candidate: Option<ShellCandidate>) {
    let Some(candidate) = candidate else { return };
    let key = format!(
        "{}{}{}",
        candidate.shell,
        if candidate.args.is_empty() { "" } else { " " },
        candidate.args.join(" "),
    );
    if candidates.iter().any(|existing| {
        format!(
            "{}{}{}",
            existing.shell,
            if existing.args.is_empty() { "" } else { " " },
            existing.args.join(" "),
        ) == key
    }) {
        return;
    }
    candidates.push(candidate);
}

fn resolve_shell_candidates(
    windows: bool,
    requested_shell: Option<&str>,
    env_shell: Option<&str>,
    env_comspec: Option<&str>,
) -> Vec<ShellCandidate> {
    let requested = shell_candidate_from_command(
        normalize_shell_command(requested_shell, windows),
        windows,
    );
    let mut candidates = Vec::new();
    push_shell_candidate(&mut candidates, requested);
    if windows {
        push_shell_candidate(
            &mut candidates,
            shell_candidate_from_command(env_comspec.map(str::to_string), true),
        );
        push_shell_candidate(
            &mut candidates,
            shell_candidate_from_command(Some("powershell.exe".to_string()), true),
        );
        push_shell_candidate(
            &mut candidates,
            shell_candidate_from_command(Some("cmd.exe".to_string()), true),
        );
    } else {
        push_shell_candidate(
            &mut candidates,
            shell_candidate_from_command(normalize_shell_command(env_shell, false), false),
        );
        for shell in ["/bin/zsh", "/bin/bash", "/bin/sh", "zsh", "bash", "sh"] {
            push_shell_candidate(
                &mut candidates,
                shell_candidate_from_command(Some(shell.to_string()), false),
            );
        }
    }
    candidates
}

fn default_shell_command() -> String {
    if cfg!(target_os = "windows") {
        "powershell.exe".to_string()
    } else {
        std::env::var("SHELL").unwrap_or_else(|_| "bash".to_string())
    }
}

fn shell_candidates() -> Vec<ShellCandidate> {
    let windows = cfg!(target_os = "windows");
    let requested = default_shell_command();
    let env_shell = std::env::var("SHELL").ok();
    let env_comspec = std::env::var("ComSpec")
        .ok()
        .or_else(|| std::env::var("COMSPEC").ok());
    resolve_shell_candidates(
        windows,
        Some(&requested),
        env_shell.as_deref(),
        env_comspec.as_deref(),
    )
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProcessNode {
    pid: u32,
    command: String,
}

type ProcessChildrenMap = HashMap<u32, Vec<ProcessNode>>;

fn capture_process_children_map(system: &mut System) -> ProcessChildrenMap {
    system.refresh_processes();
    let mut children = ProcessChildrenMap::new();
    for (pid, process) in system.processes() {
        let command = if process.cmd().is_empty() {
            process.name().to_string()
        } else {
            process
                .cmd()
                .iter()
                .map(|part| part.to_string())
                .collect::<Vec<_>>()
                .join(" ")
        };
        let parent = process.parent().map(|pid| pid.as_u32()).unwrap_or(0);
        children.entry(parent).or_default().push(ProcessNode {
            pid: pid.as_u32(),
            command,
        });
    }
    children
}

fn process_executable_name(command: &str) -> String {
    let trimmed = command.trim_start();
    let first = if trimmed.starts_with('"') {
        trimmed[1..].split('"').next().unwrap_or_default()
    } else {
        trimmed.split_whitespace().next().unwrap_or_default()
    };
    let normalized = first.replace('\\', "/");
    let mut name = normalized
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    for suffix in [".cmd", ".com", ".exe"] {
        if let Some(stripped) = name.strip_suffix(suffix) {
            name = stripped.to_string();
            break;
        }
    }
    name
}

fn is_shell_like_process_name(command: &str) -> bool {
    matches!(
        process_executable_name(command).as_str(),
        "bash"
            | "cmd"
            | "dash"
            | "fish"
            | "ksh"
            | "login"
            | "nu"
            | "powershell"
            | "pwsh"
            | "screen"
            | "sh"
            | "tcsh"
            | "tmux"
            | "zellij"
            | "zsh"
    )
}

fn normalize_process_token(token: &str) -> String {
    process_executable_name(token)
}

fn derive_process_cli_kind(command: &str) -> Option<&'static str> {
    let lower = command.to_ascii_lowercase();
    if lower.contains("@openai/codex") {
        return Some("codex");
    }
    if lower.contains("@anthropic-ai/claude-code")
        || lower.contains("anthropic\\claude-code")
        || lower.contains("anthropic/claude-code")
    {
        return Some("claude");
    }
    if lower.contains("google-antigravity/antigravity-cli") {
        return Some("antigravity");
    }
    for token in lower.split_whitespace() {
        match normalize_process_token(token).as_str() {
            "codex" | "codex-cli" => return Some("codex"),
            "claude" | "claude-code" | "claude_code" => return Some("claude"),
            "agy" | "antigravity" | "antigravity-cli" => return Some("antigravity"),
            _ => {}
        }
    }
    None
}

const MAX_TERMINAL_INPUT_BUFFER_UTF16: usize = 512;
const MAX_TERMINAL_TITLE_UTF16: usize = 48;
const GENERIC_TERMINAL_THREAD_TITLE: &str = "New terminal";

fn utf16_len(value: &str) -> usize {
    value.chars().map(char::len_utf16).sum()
}

fn utf16_truncate(value: &str, max_units: usize) -> String {
    if utf16_len(value) <= max_units {
        return value.to_string();
    }
    let mut units = 0;
    let mut end = 0;
    for (index, ch) in value.char_indices() {
        let width = ch.len_utf16();
        if units + width > max_units {
            break;
        }
        units += width;
        end = index + ch.len_utf8();
    }
    value[..end].trim_end().to_string()
}

fn utf16_tail(value: &str, max_units: usize) -> String {
    if utf16_len(value) <= max_units {
        return value.to_string();
    }
    let mut start = value.len();
    let mut units = 0;
    for (index, ch) in value.char_indices().rev() {
        let width = ch.len_utf16();
        if units + width > max_units {
            break;
        }
        units += width;
        start = index;
    }
    value[start..].to_string()
}

fn normalize_terminal_command_token(token: &str) -> String {
    let normalized_path = token.replace('\\', "/");
    for segment in normalized_path.split('/').rev() {
        if !segment.is_empty() {
            return segment.to_lowercase();
        }
    }
    normalized_path.to_lowercase()
}

fn strip_terminal_script_extension(token: &str) -> String {
    let lower = token.to_lowercase();
    for suffix in [
        ".cjs", ".cts", ".js", ".jsx", ".mjs", ".mts", ".py", ".ts", ".tsx",
    ] {
        if let Some(stripped) = lower.strip_suffix(suffix) {
            return stripped.to_string();
        }
    }
    lower
}

fn terminal_cli_kind_from_normalized_token(token: &str) -> Option<&'static str> {
    let normalized = strip_terminal_script_extension(token.trim());
    if normalized.is_empty() {
        return None;
    }
    if matches!(normalized.as_str(), "codex" | "codex-cli") || normalized == "@openai/codex" {
        return Some("codex");
    }
    if matches!(normalized.as_str(), "claude" | "claude-code" | "claude_code")
        || normalized == "@anthropic-ai/claude-code"
    {
        return Some("claude");
    }
    if matches!(normalized.as_str(), "agy" | "antigravity" | "antigravity-cli") {
        return Some("antigravity");
    }
    None
}

fn terminal_cli_kind_from_tokens(tokens: &[String]) -> Option<&'static str> {
    tokens.iter().find_map(|token| {
        terminal_cli_kind_from_normalized_token(&normalize_terminal_command_token(token))
    })
}

fn is_terminal_env_assignment(token: &str) -> bool {
    let mut chars = token.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first == '_' || first.is_ascii_alphabetic()) {
        return false;
    }
    let mut saw_equals = false;
    for ch in chars {
        if ch == '=' {
            saw_equals = true;
            break;
        }
        if !(ch == '_' || ch.is_ascii_alphanumeric()) {
            return false;
        }
    }
    saw_equals
}

fn tokenize_terminal_shell_command(command: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escape_next = false;
    for ch in command.trim().chars() {
        if escape_next {
            current.push(ch);
            escape_next = false;
            continue;
        }
        if ch == '\\' {
            escape_next = quote != Some('\'');
            if !escape_next {
                current.push(ch);
            }
            continue;
        }
        if let Some(active_quote) = quote {
            if ch == active_quote {
                quote = None;
            } else {
                current.push(ch);
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            continue;
        }
        if ch.is_whitespace() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            continue;
        }
        current.push(ch);
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn strip_terminal_shell_prefixes(tokens: &[String]) -> Vec<String> {
    let mut start = 0;
    while tokens
        .get(start)
        .is_some_and(|token| is_terminal_env_assignment(token))
    {
        start += 1;
    }
    while tokens.get(start).is_some_and(|token| {
        matches!(
            normalize_terminal_command_token(token).as_str(),
            "builtin" | "command" | "env" | "noglob" | "nocorrect" | "sudo"
        )
    }) {
        start += 1;
        while tokens
            .get(start)
            .is_some_and(|token| is_terminal_env_assignment(token))
        {
            start += 1;
        }
    }
    tokens.get(start..).unwrap_or(&[]).to_vec()
}

fn unwrap_terminal_executor_command(tokens: Vec<String>) -> Vec<String> {
    let first = normalize_terminal_command_token(tokens.first().map(String::as_str).unwrap_or(""));
    let second = normalize_terminal_command_token(tokens.get(1).map(String::as_str).unwrap_or(""));
    if matches!(first.as_str(), "npx" | "bunx") && tokens.get(1).is_some() {
        return tokens[1..].to_vec();
    }
    if first == "pnpm" && second == "dlx" && tokens.get(2).is_some() {
        return tokens[2..].to_vec();
    }
    if first == "npm" && second == "exec" && tokens.get(2).is_some() {
        return tokens[2..].to_vec();
    }
    tokens
}

fn derive_terminal_package_manager_title(tokens: &[String]) -> Option<String> {
    let normalized: Vec<String> = tokens
        .iter()
        .map(|token| normalize_terminal_command_token(token))
        .collect();
    let first = normalized.first()?;
    if !matches!(first.as_str(), "bun" | "npm" | "pnpm" | "yarn") {
        return None;
    }
    let second = normalized.get(1);
    if second.is_some_and(|value| matches!(value.as_str(), "create" | "dlx" | "exec" | "run"))
        && let Some(third) = normalized.get(2)
    {
        return Some(format!("{} {} {}", first, second.unwrap(), third));
    }
    if let Some(second) = second {
        return Some(format!("{first} {second}"));
    }
    Some(first.clone())
}

fn derive_terminal_command_identity(command: &str) -> Option<(Option<&'static str>, String)> {
    let stripped = command.trim();
    if stripped.is_empty() {
        return None;
    }
    let base_tokens = strip_terminal_shell_prefixes(&tokenize_terminal_shell_command(stripped));
    if base_tokens.is_empty() {
        return None;
    }
    let tokens = unwrap_terminal_executor_command(base_tokens);
    let normalized: Vec<String> = tokens
        .iter()
        .map(|token| normalize_terminal_command_token(token))
        .collect();
    let first = normalized.first()?.as_str();
    if first.is_empty()
        || matches!(
            first,
            "." | "alias" | "cd" | "clear" | "exit" | "export" | "history" | "la" | "ll"
                | "logout" | "ls" | "pwd" | "reset" | "source" | "unalias" | "unset"
        )
    {
        return None;
    }
    let second = normalized.get(1).map(String::as_str);
    let cli_kind = terminal_cli_kind_from_tokens(&tokens);
    if cli_kind == Some("codex") {
        return Some((cli_kind, "Codex CLI".to_string()));
    }
    if cli_kind == Some("claude") || (first == "claude" && second == Some("code")) {
        return Some((Some("claude"), "Claude Code".to_string()));
    }
    if cli_kind == Some("antigravity") {
        return Some((cli_kind, "Antigravity CLI".to_string()));
    }
    if first == "git" {
        let title = second
            .map(|second| format!("git {second}"))
            .unwrap_or_else(|| "git".to_string());
        return Some((None, utf16_truncate(&title, MAX_TERMINAL_TITLE_UTF16)));
    }
    if let Some(title) = derive_terminal_package_manager_title(&tokens) {
        return Some((None, utf16_truncate(&title, MAX_TERMINAL_TITLE_UTF16)));
    }
    let generic_title = normalized
        .iter()
        .take(2)
        .cloned()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string();
    (!generic_title.is_empty())
        .then(|| (None, utf16_truncate(&generic_title, MAX_TERMINAL_TITLE_UTF16)))
}

fn consume_terminal_identity_input(
    buffer: &str,
    data: &str,
) -> (String, Option<(Option<&'static str>, String)>) {
    if data.contains('\u{1b}') {
        return (buffer.to_string(), None);
    }
    let mut next_buffer = buffer.to_string();
    let mut next_identity = None;
    for ch in data.chars() {
        if ch == '\r' || ch == '\n' {
            next_identity = derive_terminal_command_identity(&next_buffer);
            next_buffer.clear();
            continue;
        }
        if ch == '\u{8}' || ch == '\u{7f}' {
            next_buffer.pop();
            continue;
        }
        if ch == '\t' {
            next_buffer.push(' ');
            continue;
        }
        if ch == '\u{3}' || ch == '\u{4}' || ch == '\u{15}' {
            next_buffer.clear();
            continue;
        }
        if ch >= ' ' {
            next_buffer.push(ch);
        }
    }
    (utf16_tail(&next_buffer, MAX_TERMINAL_INPUT_BUFFER_UTF16), next_identity)
}

fn consume_terminal_title_input(buffer: &str, data: &str) -> (String, Option<String>) {
    let (buffer, identity) = consume_terminal_identity_input(buffer, data);
    (buffer, identity.map(|(_, title)| title))
}

fn terminal_title_buffer_key(thread_id: &str, terminal_id: &str) -> String {
    format!("{thread_id}\0{terminal_id}")
}

static TERMINAL_TITLE_INPUT_BUFFERS: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn reset_terminal_title_buffer(thread_id: &str, terminal_id: Option<&str>) {
    let mut buffers = TERMINAL_TITLE_INPUT_BUFFERS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(terminal_id) = terminal_id.filter(|value| !value.is_empty()) {
        buffers.remove(&terminal_title_buffer_key(thread_id, terminal_id));
        return;
    }
    let prefix = format!("{thread_id}\0");
    buffers.retain(|key, _| !key.starts_with(&prefix));
}

fn consume_terminal_title_write(
    thread_id: &str,
    terminal_id: &str,
    current_title: Option<&str>,
    data: &str,
) -> Option<String> {
    let key = terminal_title_buffer_key(thread_id, terminal_id);
    let mut buffers = TERMINAL_TITLE_INPUT_BUFFERS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let (next_buffer, title) = consume_terminal_title_input(buffers.get(&key).map_or("", String::as_str), data);
    if next_buffer.is_empty() {
        buffers.remove(&key);
    } else {
        buffers.insert(key, next_buffer);
    }
    if title.is_none() || current_title.unwrap_or("").trim() != GENERIC_TERMINAL_THREAD_TITLE {
        return None;
    }
    title
}

/// Best-effort upstream terminal-first auto-rename. Terminal writes must never
/// fail because thread metadata is unavailable or the orchestration store is busy.
pub(crate) fn maybe_auto_rename_terminal_thread(thread_id: &str, terminal_id: &str, data: &str) {
    let Ok(conn) = crate::orchestration_engine::open_state_rw_pub() else {
        return;
    };
    let current_title: Option<String> = conn
        .query_row(
            "SELECT title FROM projection_threads WHERE thread_id = ?1 AND deleted_at IS NULL",
            rusqlite::params![thread_id],
            |row| row.get(0),
        )
        .ok();
    let Some(current_title) = current_title else {
        return;
    };
    let Some(next_title) = consume_terminal_title_write(
        thread_id,
        terminal_id,
        Some(current_title.as_str()),
        data,
    ) else {
        return;
    };
    let command = json!({
        "type": "thread.meta.update",
        "commandId": format!("server:terminal-title-rename:{}", crate::os_random::uuid_v4()),
        "threadId": thread_id,
        "title": next_title,
    });
    let Some(command) = command.as_object() else {
        return;
    };
    let _ = crate::orchestration_engine::handle(
        "orchestration.dispatchCommand",
        &Value::Object(command.clone()),
    );
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
struct SubprocessActivity {
    cli_kind: Option<&'static str>,
    has_running_subprocess: bool,
    has_provider_descendant: bool,
    has_non_provider_subprocess: bool,
}

fn include_child_activity(
    activity: &mut SubprocessActivity,
    command: &str,
    nested: SubprocessActivity,
) {
    let child_cli_kind = derive_process_cli_kind(command);
    let shell_like = is_shell_like_process_name(command);
    if activity.cli_kind.is_none() {
        activity.cli_kind = child_cli_kind.or(nested.cli_kind);
    }
    activity.has_provider_descendant = activity.has_provider_descendant
        || child_cli_kind.is_some()
        || nested.has_provider_descendant;
    activity.has_non_provider_subprocess = activity.has_non_provider_subprocess
        || (child_cli_kind.is_none() && !shell_like)
        || nested.has_non_provider_subprocess;
    activity.has_running_subprocess =
        activity.has_running_subprocess || !shell_like || nested.has_running_subprocess;
}

fn inspect_subprocess_activity(
    parent_pid: u32,
    children: &ProcessChildrenMap,
) -> SubprocessActivity {
    fn visit(parent_pid: u32, children: &ProcessChildrenMap, depth: usize) -> SubprocessActivity {
        if depth > 64 {
            return SubprocessActivity {
                cli_kind: None,
                has_running_subprocess: true,
                has_provider_descendant: false,
                has_non_provider_subprocess: true,
            };
        }
        let mut activity = SubprocessActivity::default();
        for child in children.get(&parent_pid).cloned().unwrap_or_default() {
            let nested = visit(child.pid, children, depth + 1);
            include_child_activity(&mut activity, &child.command, nested);
        }
        activity
    }
    visit(parent_pid, children, 0)
}

fn descendant_pids(root_pid: u32, children: &ProcessChildrenMap) -> Vec<u32> {
    let mut out = Vec::new();
    let mut stack: Vec<u32> = children
        .get(&root_pid)
        .map(|nodes| nodes.iter().map(|node| node.pid).collect())
        .unwrap_or_default();
    while let Some(pid) = stack.pop() {
        if out.iter().any(|existing| *existing == pid) {
            continue;
        }
        out.push(pid);
        if let Some(nodes) = children.get(&pid) {
            stack.extend(nodes.iter().map(|node| node.pid));
        }
    }
    out
}

fn terminate_process_tree(session: &Session) {
    let pid = session.pid;
    if pid == 0 {
        // A session that never spawned (or whose spawn failed) has no child.
        if let Some(child) = session
            .child
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            let _ = child.kill();
        }
        return;
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        let pid_text = pid.to_string();
        let graceful = std::process::Command::new("taskkill")
            .args(["/PID", &pid_text, "/T"])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        if graceful.is_err() {
            if let Some(child) = session
                .child
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut()
            {
                let _ = child.kill();
            }
        }
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1_000));
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", &pid_text, "/T", "/F"])
                .creation_flags(CREATE_NO_WINDOW)
                .status();
        });
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mut system = System::new();
        let children = capture_process_children_map(&mut system);
        let descendants = descendant_pids(pid, &children);
        unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
            for descendant in &descendants {
                libc::kill(*descendant as i32, libc::SIGTERM);
            }
        }
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1_000));
            unsafe {
                libc::kill(pid as i32, libc::SIGKILL);
                for descendant in descendants {
                    libc::kill(descendant as i32, libc::SIGKILL);
                }
            }
        });
    }
}

fn subprocess_activity_for_session(session: &Session) -> SubprocessActivity {
    let mut system = System::new();
    let children = capture_process_children_map(&mut system);
    inspect_subprocess_activity(session.pid, &children)
}

fn session_activity_busy(session: &Session, inspection_started_ms: u64) -> bool {
    let activity = subprocess_activity_for_session(session);
    activity.has_running_subprocess || session_recent_input_active(session, inspection_started_ms)
}

fn session_recent_input_active(session: &Session, inspection_started_ms: u64) -> bool {
    let last_input = session.last_input_ms.load(Ordering::Relaxed);
    last_input > 0 && last_input >= inspection_started_ms.saturating_sub(1_000)
}

fn emit_activity_event(session: &Arc<Session>) {
    let running = session.has_running_subprocess.load(Ordering::Relaxed);
    let cli_kind = *session
        .detected_cli_kind
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let managed_state = *session
        .managed_agent_state
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let agent_state = if let Some(state) = managed_state {
        Value::String(state.to_string())
    } else if running && cli_kind.is_some() {
        Value::String("running".to_string())
    } else {
        Value::Null
    };
    session.emit(json!({
        "type": "activity",
        "hasRunningSubprocess": running,
        "cliKind": cli_kind.map(Value::from).unwrap_or(Value::Null),
        "agentState": agent_state,
    }));
}

fn update_activity_state(
    session: &Arc<Session>,
    running: bool,
    detected_cli_kind: Option<&'static str>,
    provider_descendant_observed: bool,
) {
    let running_changed = session
        .has_running_subprocess
        .swap(running, Ordering::Relaxed)
        != running;
    let detected_changed = {
        let mut detected = session
            .detected_cli_kind
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let changed = *detected != detected_cli_kind;
        *detected = detected_cli_kind;
        changed
    };
    let observed_changed = session
        .provider_descendant_observed
        .swap(provider_descendant_observed, Ordering::Relaxed)
        != provider_descendant_observed;
    if running_changed || detected_changed || observed_changed {
        *session
            .updated_at
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = now_iso();
        emit_activity_event(session);
    }
}

fn consume_session_input_identity(session: &Arc<Session>, data: &str) {
    let identity = {
        let mut pending = session
            .pending_input_buffer
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (next_buffer, identity) = consume_terminal_identity_input(&pending, data);
        *pending = next_buffer;
        identity
    };
    if let Some((identity_cli_kind, _)) = identity {
        let current_cli_kind = *session
            .detected_cli_kind
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if identity_cli_kind != current_cli_kind {
            update_activity_state(
                session,
                session.has_running_subprocess.load(Ordering::Relaxed),
                identity_cli_kind,
                false,
            );
        }
    }
    let submitted_prompt = data.contains('\r') || data.contains('\n');
    if submitted_prompt
        && session
            .detected_cli_kind
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        && !session.has_running_subprocess.load(Ordering::Relaxed)
    {
        let detected_cli_kind = *session
            .detected_cli_kind
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        update_activity_state(
            session,
            true,
            detected_cli_kind,
            session.provider_descendant_observed.load(Ordering::Relaxed),
        );
    }
}

fn evaluate_polled_activity(
    session: &Session,
    activity: &SubprocessActivity,
    now: u64,
) -> (bool, Option<&'static str>, bool) {
    let detected_cli_kind = *session
        .detected_cli_kind
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let provider_descendant_observed = session
        .provider_descendant_observed
        .load(Ordering::Relaxed)
        || (detected_cli_kind.is_some() && activity.has_provider_descendant);
    let provider_busy = is_provider_session_busy(session, now);
    let should_clear_detected = detected_cli_kind.is_some()
        && !activity.has_provider_descendant
        && (provider_descendant_observed || !provider_busy);
    let has_running_subprocess = if session.managed_agent_observed.load(Ordering::Relaxed) {
        // Hooks have fired — trust them as the sole source of truth (superset
        // model). Only non-provider subprocesses (e.g. a user-spawned build)
        // add to the hook-reported state.
        session.managed_agent_running.load(Ordering::Relaxed)
            || activity.has_non_provider_subprocess
    } else if activity.has_provider_descendant {
        activity.has_non_provider_subprocess || provider_busy
    } else {
        activity.has_running_subprocess
    };
    let next_detected_cli_kind = if should_clear_detected {
        None
    } else {
        detected_cli_kind
    };
    let next_provider_descendant_observed = next_detected_cli_kind
        .map(|_| provider_descendant_observed)
        .unwrap_or(false);
    (
        has_running_subprocess,
        next_detected_cli_kind,
        next_provider_descendant_observed,
    )
}

fn is_provider_session_busy(session: &Session, now: u64) -> bool {
    let last_input = session.last_input_ms.load(Ordering::Relaxed);
    let last_output = session.last_output_ms.load(Ordering::Relaxed);
    if last_input == 0 && last_output == 0 {
        return false;
    }
    if last_output >= last_input {
        now.saturating_sub(last_output) <= PROVIDER_OUTPUT_ACTIVITY_GRACE_MS
    } else {
        now.saturating_sub(last_input) <= PROVIDER_INPUT_ACTIVITY_GRACE_MS
    }
}

static ACTIVITY_WAKE: LazyLock<(Mutex<()>, Condvar)> =
    LazyLock::new(|| (Mutex::new(()), Condvar::new()));

fn wake_activity_polling() {
    let (_lock, condvar) = &*ACTIVITY_WAKE;
    condvar.notify_one();
}

fn wait_activity_poll(any_busy: bool) {
    let (lock, condvar) = &*ACTIVITY_WAKE;
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let _ = condvar
        .wait_timeout(
            guard,
            std::time::Duration::from_millis(if any_busy { 1_000 } else { 8_000 }),
        )
        .unwrap_or_else(|e| e.into_inner());
}

fn ensure_activity_polling() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::Relaxed) {
        return;
    }
    std::thread::spawn(|| {
        let mut system = System::new();
        loop {
            let sessions: Vec<Arc<Session>> = STORE
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .filter(|session| {
                    session.pid > 0
                        && *session.status.lock().unwrap_or_else(|e| e.into_inner()) == "running"
                })
                .cloned()
                .collect();
            if sessions.is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(500));
                continue;
            }
            let inspection_started = now_ms();
            let children = capture_process_children_map(&mut system);
            let mut any_busy = false;
            for session in sessions {
                let still_running = STORE
                    .sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&session.key())
                    .map(|current| Arc::ptr_eq(current, &session))
                    .unwrap_or(false)
                    && *session.status.lock().unwrap_or_else(|e| e.into_inner()) == "running";
                if !still_running {
                    continue;
                }
                let activity = inspect_subprocess_activity(session.pid, &children);
                let has_running_subprocess = {
                    let _activity_guard = session
                        .activity_lock
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let (has_running_subprocess, next_detected_cli_kind, next_provider_descendant_observed) =
                        evaluate_polled_activity(&session, &activity, inspection_started);
                    update_activity_state(
                        &session,
                        has_running_subprocess,
                        next_detected_cli_kind,
                        next_provider_descendant_observed,
                    );
                    has_running_subprocess
                };
                any_busy |= has_running_subprocess;
            }
            wait_activity_poll(any_busy);
        }
    });
}


#[derive(Default)]
struct Utf8StreamDecoder {
    pending: Vec<u8>,
}

impl Utf8StreamDecoder {
    fn push(&mut self, bytes: &[u8]) -> String {
        let mut input = std::mem::take(&mut self.pending);
        input.extend_from_slice(bytes);
        let mut output = String::new();
        let mut offset = 0usize;
        while offset < input.len() {
            match std::str::from_utf8(&input[offset..]) {
                Ok(valid) => {
                    output.push_str(valid);
                    offset = input.len();
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    if valid > 0 {
                        output.push_str(std::str::from_utf8(&input[offset..offset + valid]).unwrap_or(""));
                        offset += valid;
                    }
                    if let Some(invalid_len) = error.error_len() {
                        output.push('\u{fffd}');
                        offset += invalid_len;
                    } else {
                        self.pending.extend_from_slice(&input[offset..]);
                        break;
                    }
                }
            }
        }
        output
    }
}

#[derive(Default)]
enum ModeReplayParseState {
    #[default]
    Ground,
    Escape,
    Csi { sequence: String, overflow: bool },
    Osc { after_escape: bool },
}

struct ModeReplayTracker {
    parse_state: ModeReplayParseState,
    application_cursor_keys: bool,
    application_keypad: bool,
    bracketed_paste: bool,
    insert_mode: bool,
    origin_mode: bool,
    reverse_wraparound: bool,
    send_focus: bool,
    wraparound: bool,
    cursor_hidden: bool,
    kitty_flags: usize,
    kitty_stack: Vec<usize>,
}

impl Default for ModeReplayTracker {
    fn default() -> Self {
        Self {
            parse_state: ModeReplayParseState::Ground,
            application_cursor_keys: false,
            application_keypad: false,
            bracketed_paste: false,
            insert_mode: false,
            origin_mode: false,
            reverse_wraparound: false,
            send_focus: false,
            wraparound: true,
            cursor_hidden: false,
            kitty_flags: 0,
            kitty_stack: Vec::new(),
        }
    }
}

impl ModeReplayTracker {
    fn reset_modes(&mut self) {
        self.application_cursor_keys = false;
        self.application_keypad = false;
        self.bracketed_paste = false;
        self.insert_mode = false;
        self.origin_mode = false;
        self.reverse_wraparound = false;
        self.send_focus = false;
        self.wraparound = true;
        self.cursor_hidden = false;
    }

    fn feed(&mut self, data: &str) {
        for ch in data.chars() {
            let state = std::mem::replace(&mut self.parse_state, ModeReplayParseState::Ground);
            self.parse_state = match state {
                ModeReplayParseState::Ground => match ch {
                    '\u{1b}' => ModeReplayParseState::Escape,
                    '\u{9b}' => ModeReplayParseState::Csi {
                        sequence: String::new(),
                        overflow: false,
                    },
                    '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => {
                        ModeReplayParseState::Osc {
                            after_escape: false,
                        }
                    }
                    _ => ModeReplayParseState::Ground,
                },
                ModeReplayParseState::Escape => match ch {
                    '[' => ModeReplayParseState::Csi {
                        sequence: String::new(),
                        overflow: false,
                    },
                    ']' | 'P' | 'X' | '^' | '_' => ModeReplayParseState::Osc {
                        after_escape: false,
                    },
                    '=' => {
                        self.application_keypad = true;
                        ModeReplayParseState::Ground
                    }
                    '>' => {
                        self.application_keypad = false;
                        ModeReplayParseState::Ground
                    }
                    'c' => {
                        self.reset_modes();
                        ModeReplayParseState::Ground
                    }
                    '\u{1b}' => ModeReplayParseState::Escape,
                    _ => ModeReplayParseState::Ground,
                },
                ModeReplayParseState::Csi {
                    mut sequence,
                    mut overflow,
                } => {
                    if ('\x40'..='\x7e').contains(&ch) {
                        if !overflow {
                            self.handle_csi(&sequence, ch);
                        }
                        ModeReplayParseState::Ground
                    } else if ch == '\u{1b}' {
                        ModeReplayParseState::Escape
                    } else {
                        if sequence.len() < 128 {
                            sequence.push(ch);
                        } else {
                            overflow = true;
                        }
                        ModeReplayParseState::Csi {
                            sequence,
                            overflow,
                        }
                    }
                }
                ModeReplayParseState::Osc { after_escape } => {
                    if ch == '\u{7}' || ch == '\u{9c}' || (after_escape && ch == '\\') {
                        ModeReplayParseState::Ground
                    } else {
                        ModeReplayParseState::Osc {
                            after_escape: ch == '\u{1b}',
                        }
                    }
                }
            };
        }
    }

    fn handle_csi(&mut self, sequence: &str, final_byte: char) {
        if final_byte == 'u' {
            self.handle_kitty_keyboard(sequence);
            return;
        }
        if final_byte != 'h' && final_byte != 'l' {
            return;
        }
        let enabled = final_byte == 'h';
        let (private, parameters) = if let Some(rest) = sequence.strip_prefix('?') {
            (true, rest)
        } else {
            (false, sequence)
        };
        for parameter in parameters.split(';') {
            let Ok(mode) = parameter.parse::<u32>() else {
                continue;
            };
            if private {
                match mode {
                    1 => self.application_cursor_keys = enabled,
                    6 => self.origin_mode = enabled,
                    7 => self.wraparound = enabled,
                    25 => self.cursor_hidden = !enabled,
                    45 => self.reverse_wraparound = enabled,
                    66 => self.application_keypad = enabled,
                    1004 => self.send_focus = enabled,
                    2004 => self.bracketed_paste = enabled,
                    _ => {}
                }
            } else if mode == 4 {
                self.insert_mode = enabled;
            }
        }
    }

    fn handle_kitty_keyboard(&mut self, sequence: &str) {
        let Some(command) = sequence.chars().next() else {
            return;
        };
        if !matches!(command, '<' | '>' | '=') {
            return;
        }
        let parameters = &sequence[command.len_utf8()..];
        if !parameters
            .chars()
            .all(|ch| ch.is_ascii_digit() || ch == ';')
        {
            return;
        }
        let flags = parameters
            .split(';')
            .next()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        match command {
            '>' => {
                self.kitty_stack.push(self.kitty_flags);
                self.kitty_flags = flags;
            }
            '<' => {
                self.kitty_flags = self.kitty_stack.pop().unwrap_or(0);
            }
            '=' => {
                self.kitty_flags = flags;
                self.kitty_stack.clear();
            }
            _ => {}
        }
    }

    fn resize(&mut self, _cols: u16, _rows: u16) {}

    fn build_preamble(&self) -> String {
        let mut parts = String::new();
        if self.application_cursor_keys {
            parts.push_str("\u{1b}[?1h");
        }
        if self.application_keypad {
            parts.push_str("\u{1b}[?66h");
        }
        if self.bracketed_paste {
            parts.push_str("\u{1b}[?2004h");
        }
        if self.insert_mode {
            parts.push_str("\u{1b}[4h");
        }
        if self.origin_mode {
            parts.push_str("\u{1b}[?6h");
        }
        if self.reverse_wraparound {
            parts.push_str("\u{1b}[?45h");
        }
        if self.send_focus {
            parts.push_str("\u{1b}[?1004h");
        }
        if !self.wraparound {
            parts.push_str("\u{1b}[?7l");
        }
        if self.cursor_hidden {
            parts.push_str("\u{1b}[?25l");
        }
        // Do not replay mouse tracking modes: the TUI that enabled them may be
        // gone after renderer reattach.
        if self.kitty_flags > 0 {
            parts.push_str(&format!("\u{1b}[={};1u", self.kitty_flags));
        }
        parts
    }
}

struct OutputBatch {
    pending: Vec<u8>,
    first_at: Option<Instant>,
    decoder: Utf8StreamDecoder,
    deferred_decode_bytes: usize,
    closed: bool,
}

impl Default for OutputBatch {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            first_at: None,
            decoder: Utf8StreamDecoder::default(),
            deferred_decode_bytes: 0,
            closed: false,
        }
    }
}

const HISTORY_LINE_MAX: usize = 5_000;
const MAX_PENDING_CONTROL_SEQUENCE_LENGTH: usize = 65_536;
const STRING_TERMINATOR: &str = "\u{1b}\\";
const TERMINAL_HOOK_OSC_PREFIX: &str = "633;SYNARA_AGENT_EVENT=";

fn cap_history_lines(history: &str, max_lines: usize) -> String {
    if history.is_empty() {
        return String::new();
    }
    let trailing_newline = history.ends_with('\n');
    let mut lines: Vec<&str> = history.split('\n').collect();
    if trailing_newline {
        lines.pop();
    }
    if lines.len() <= max_lines {
        return history.to_string();
    }
    let capped = lines[lines.len() - max_lines..].join("\n");
    if trailing_newline {
        format!("{capped}\n")
    } else {
        capped
    }
}

fn cap_history_bytes(history: &str, max_bytes: usize, scan_window: usize) -> String {
    if history.is_empty() {
        return String::new();
    }
    if max_bytes == 0 {
        return String::new();
    }
    let bytes = history.as_bytes();
    if bytes.len() <= max_bytes {
        return history.to_string();
    }
    let cut = bytes.len() - max_bytes;
    let scan_limit = bytes.len().min(cut + scan_window);
    let mut boundary = None;
    for index in cut..scan_limit {
        match bytes[index] {
            0x1b => {
                boundary = Some(index);
                break;
            }
            0x0a => {
                boundary = Some(index + 1);
                break;
            }
            _ => {}
        }
    }
    let mut boundary = boundary.unwrap_or(cut);
    while boundary < bytes.len() && (bytes[boundary] & 0xc0) == 0x80 {
        boundary += 1;
    }
    history[boundary..].to_string()
}

fn cap_history_by_limits(history: &str, max_lines: usize, max_bytes: usize) -> String {
    cap_history_lines(&cap_history_bytes(history, max_bytes, 65_536), max_lines)
}

#[derive(Debug)]
struct TerminalHistoryBuffer {
    chunks: Vec<(String, usize)>,
    total_bytes: usize,
    cached: Option<String>,
    max_lines: usize,
    max_bytes: usize,
}

impl TerminalHistoryBuffer {
    fn new(max_lines: usize, max_bytes: usize) -> Self {
        Self {
            chunks: Vec::new(),
            total_bytes: 0,
            cached: Some(String::new()),
            max_lines,
            max_bytes,
        }
    }

    fn from_string(text: &str, max_lines: usize, max_bytes: usize) -> Self {
        let mut buffer = Self::new(max_lines, max_bytes);
        buffer.append(text);
        buffer
    }

    fn append(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        let bytes = chunk.len();
        self.chunks.push((chunk.to_string(), bytes));
        self.total_bytes += bytes;
        self.cached = None;
        while self.chunks.len() > 1 {
            let front_bytes = self.chunks[0].1;
            if self.total_bytes - front_bytes < self.max_bytes {
                break;
            }
            self.total_bytes -= front_bytes;
            self.chunks.remove(0);
        }
    }

    fn reset(&mut self) {
        self.chunks.clear();
        self.total_bytes = 0;
        self.cached = Some(String::new());
    }

    fn to_string(&mut self) -> String {
        if let Some(cached) = &self.cached {
            return cached.clone();
        }
        let joined = if self.chunks.len() == 1 {
            self.chunks[0].0.clone()
        } else {
            self.chunks
                .iter()
                .map(|(chunk, _)| chunk.as_str())
                .collect::<Vec<_>>()
                .join("")
        };
        let capped = cap_history_by_limits(&joined, self.max_lines, self.max_bytes);
        if capped.is_empty() {
            self.chunks.clear();
            self.total_bytes = 0;
        } else {
            let bytes = capped.len();
            self.chunks = vec![(capped.clone(), bytes)];
            self.total_bytes = bytes;
        }
        self.cached = Some(capped.clone());
        capped
    }
}

fn is_csi_final_byte(byte: u8) -> bool {
    (0x40..=0x7e).contains(&byte)
}

fn should_strip_csi_sequence(_body: &str, final_byte: u8) -> bool {
    final_byte != b'm'
}

fn should_strip_osc_sequence(content: &str) -> bool {
    for prefix in ["10;", "11;", "12;"] {
        if let Some(rest) = content.strip_prefix(prefix) {
            if rest.starts_with('?') || rest.starts_with("rgb:") {
                return true;
            }
        }
    }
    content.starts_with(TERMINAL_HOOK_OSC_PREFIX)
}

fn extract_osc_title(content: &str) -> Option<String> {
    let rest = content
        .strip_prefix("0;")
        .or_else(|| content.strip_prefix("2;"))?;
    let title = rest.trim();
    (!title.is_empty()).then(|| title.to_string())
}

fn extract_osc_hook_event(content: &str) -> Option<&'static str> {
    let event = content.strip_prefix(TERMINAL_HOOK_OSC_PREFIX)?.trim();
    match event {
        "Start" => Some("Start"),
        "Stop" => Some("Stop"),
        "PermissionRequest" => Some("PermissionRequest"),
        _ => None,
    }
}

fn strip_string_terminator(value: &str) -> &str {
    if let Some(stripped) = value.strip_suffix(STRING_TERMINATOR) {
        return stripped;
    }
    if let Some(stripped) = value.strip_suffix('\u{7}') {
        return stripped;
    }
    if let Some(stripped) = value.strip_suffix('\u{9c}') {
        return stripped;
    }
    value
}

fn find_string_terminator_index(input: &str, start: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            0x07 => return Some(index + 1),
            0x1b if bytes.get(index + 1) == Some(&0x5c) => return Some(index + 2),
            0xc2 if bytes.get(index + 1) == Some(&0x9c) => return Some(index + 2),
            _ => index += 1,
        }
    }
    None
}

fn utf8_char_len_at(input: &str, index: usize) -> usize {
    input[index..]
        .chars()
        .next()
        .map(char::len_utf8)
        .unwrap_or(0)
}

fn find_escape_sequence_end_index(input: &str, start: usize) -> Option<usize> {
    let mut cursor = start;
    while cursor < input.len() {
        let len = utf8_char_len_at(input, cursor);
        if len == 0 {
            break;
        }
        let ch = input[cursor..].chars().next()?;
        if (0x20..=0x2f).contains(&(ch as u32)) {
            cursor += len;
        } else {
            break;
        }
    }
    if cursor >= input.len() {
        return None;
    }
    let ch = input[cursor..].chars().next()?;
    if (0x30..=0x7e).contains(&(ch as u32)) {
        Some(cursor + ch.len_utf8())
    } else {
        Some(start + utf8_char_len_at(input, start).max(1))
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SanitizedHistoryChunk {
    visible_text: String,
    pending_control_sequence: String,
    title_signals: Vec<String>,
    hook_events: Vec<String>,
}

fn suspend_history_sequence(
    input: &str,
    start: usize,
    visible_text: String,
    title_signals: Vec<String>,
    hook_events: Vec<String>,
) -> SanitizedHistoryChunk {
    let pending = &input[start..];
    if pending.chars().count() > MAX_PENDING_CONTROL_SEQUENCE_LENGTH {
        return SanitizedHistoryChunk {
            visible_text: format!("{visible_text}{pending}{STRING_TERMINATOR}"),
            pending_control_sequence: String::new(),
            title_signals,
            hook_events,
        };
    }
    SanitizedHistoryChunk {
        visible_text,
        pending_control_sequence: pending.to_string(),
        title_signals,
        hook_events,
    }
}

fn push_osc_metadata(
    content: &str,
    is_osc: bool,
    title_signals: &mut Vec<String>,
    hook_events: &mut Vec<String>,
) {
    if let Some(event) = extract_osc_hook_event(content) {
        hook_events.push(event.to_string());
    }
    if is_osc {
        if let Some(title) = extract_osc_title(content) {
            title_signals.push(title);
        }
    }
}

fn sanitize_terminal_history_chunk(
    pending_control_sequence: &str,
    data: &str,
) -> SanitizedHistoryChunk {
    let input = format!("{pending_control_sequence}{data}");
    let bytes = input.as_bytes();
    let mut visible_text = String::new();
    let mut title_signals = Vec::new();
    let mut hook_events = Vec::new();
    let mut index = 0usize;

    macro_rules! suspend {
        ($start:expr) => {
            return suspend_history_sequence(
                &input,
                $start,
                visible_text,
                title_signals,
                hook_events,
            )
        };
    }

    while index < bytes.len() {
        if bytes[index] == 0x1b {
            let Some(&next) = bytes.get(index + 1) else {
                suspend!(index);
            };
            if next == 0x5b {
                let mut cursor = index + 2;
                let mut completed = false;
                while cursor < bytes.len() {
                    if is_csi_final_byte(bytes[cursor]) {
                        let sequence = &input[index..cursor + 1];
                        let body = &input[index + 2..cursor];
                        if !should_strip_csi_sequence(body, bytes[cursor]) {
                            visible_text.push_str(sequence);
                        }
                        index = cursor + 1;
                        completed = true;
                        break;
                    }
                    cursor += 1;
                }
                if !completed {
                    suspend!(index);
                }
                continue;
            }
            if matches!(next, 0x5d | 0x50 | 0x5e | 0x5f) {
                let Some(terminator_index) = find_string_terminator_index(&input, index + 2) else {
                    suspend!(index);
                };
                let sequence = &input[index..terminator_index];
                let content = strip_string_terminator(&input[index + 2..terminator_index]);
                push_osc_metadata(
                    content,
                    next == 0x5d,
                    &mut title_signals,
                    &mut hook_events,
                );
                if next != 0x5d || !should_strip_osc_sequence(content) {
                    visible_text.push_str(sequence);
                }
                index = terminator_index;
                continue;
            }
            let Some(end_index) = find_escape_sequence_end_index(&input, index + 1) else {
                suspend!(index);
            };
            let sequence = &input[index..end_index];
            if sequence != "\u{1b}7" && sequence != "\u{1b}8" {
                visible_text.push_str(sequence);
            }
            index = end_index;
            continue;
        }

        if bytes[index] == 0xc2 {
            match bytes.get(index + 1).copied() {
                Some(0x9b) => {
                    let mut cursor = index + 2;
                    let mut completed = false;
                    while cursor < bytes.len() {
                        if is_csi_final_byte(bytes[cursor]) {
                            let sequence = &input[index..cursor + 1];
                            let body = &input[index + 2..cursor];
                            if !should_strip_csi_sequence(body, bytes[cursor]) {
                                visible_text.push_str(sequence);
                            }
                            index = cursor + 1;
                            completed = true;
                            break;
                        }
                        cursor += 1;
                    }
                    if !completed {
                        suspend!(index);
                    }
                    continue;
                }
                Some(control @ (0x90 | 0x9d | 0x9e | 0x9f)) => {
                    let Some(terminator_index) = find_string_terminator_index(&input, index + 2)
                    else {
                        suspend!(index);
                    };
                    let sequence = &input[index..terminator_index];
                    let content = strip_string_terminator(&input[index + 2..terminator_index]);
                    push_osc_metadata(
                        content,
                        control == 0x9d,
                        &mut title_signals,
                        &mut hook_events,
                    );
                    if control != 0x9d || !should_strip_osc_sequence(content) {
                        visible_text.push_str(sequence);
                    }
                    index = terminator_index;
                    continue;
                }
                _ => {}
            }
        }

        let len = utf8_char_len_at(&input, index).max(1);
        visible_text.push_str(&input[index..(index + len).min(input.len())]);
        index += len;
    }

    SanitizedHistoryChunk {
        visible_text,
        pending_control_sequence: String::new(),
        title_signals,
        hook_events,
    }
}

const HISTORY_PERSIST_DEBOUNCE: Duration = Duration::from_millis(250);

type TerminalHistoryKey = (String, String);

struct PendingHistoryWrite {
    session: Arc<Session>,
    dirty_at: Instant,
}

enum HistoryFlushPayload {
    None,
    History(String),
}

enum HistoryPersistMessage {
    Dirty {
        key: TerminalHistoryKey,
        session: Arc<Session>,
        dirty_at: Instant,
    },
    Flush {
        key: TerminalHistoryKey,
        payload: HistoryFlushPayload,
        ack: mpsc::Sender<()>,
    },
    FlushThread {
        thread_id: String,
        ack: mpsc::Sender<()>,
    },
    NotePersisted {
        key: TerminalHistoryKey,
        history: String,
    },
    Release {
        key: TerminalHistoryKey,
    },
    ReleaseThread {
        thread_id: String,
    },
}

fn terminal_logs_dir() -> PathBuf {
    PathBuf::from(crate::todo::state_dir())
        .join("logs")
        .join("terminals")
}

fn encoded_history_token(value: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.as_bytes())
}

fn safe_thread_history_id(thread_id: &str) -> String {
    format!("terminal_{}", encoded_history_token(thread_id))
}

fn legacy_safe_thread_history_id(thread_id: &str) -> String {
    thread_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn terminal_history_path(thread_id: &str, terminal_id: &str) -> PathBuf {
    let thread_part = safe_thread_history_id(thread_id);
    if terminal_id == DEFAULT_TERMINAL_ID {
        return terminal_logs_dir().join(format!("{thread_part}.log"));
    }
    terminal_logs_dir().join(format!(
        "{thread_part}_{}.log",
        encoded_history_token(terminal_id)
    ))
}

fn legacy_terminal_history_path(thread_id: &str) -> PathBuf {
    terminal_logs_dir().join(format!("{}.log", legacy_safe_thread_history_id(thread_id)))
}

static HISTORY_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn write_terminal_history_file(path: &PathBuf, history: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let temp = path.with_file_name(format!(
        "{}.tmp-{}-{}",
        path.file_name().and_then(|name| name.to_str()).unwrap_or("terminal.log"),
        std::process::id(),
        HISTORY_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed) + 1,
    ));
    std::fs::write(&temp, history).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600));
    }
    match std::fs::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(first_error) => {
            let _ = std::fs::remove_file(path);
            match std::fs::rename(&temp, path) {
                Ok(()) => Ok(()),
                Err(second_error) => {
                    let _ = std::fs::remove_file(&temp);
                    Err(format!("{first_error}; retry after removing destination failed: {second_error}"))
                }
            }
        }
    }
}

fn write_cached_history(
    persisted: &mut HashMap<TerminalHistoryKey, String>,
    key: &TerminalHistoryKey,
    history: &str,
) {
    if persisted.get(key).is_some_and(|persisted| persisted == history) {
        return;
    }
    match write_terminal_history_file(&terminal_history_path(&key.0, &key.1), history) {
        Ok(()) => {
            persisted.insert(key.clone(), history.to_string());
        }
        Err(error) => {
            eprintln!(
                "failed to persist terminal history for thread {} terminal {}: {error}",
                key.0, key.1
            );
        }
    }
}

fn write_pending_history(
    persisted: &mut HashMap<TerminalHistoryKey, String>,
    key: &TerminalHistoryKey,
    session: &Session,
) {
    let history = {
        let mut history = session
            .history
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        history.to_string()
    };
    write_cached_history(persisted, key, &history);
}

fn handle_history_flush(
    pending: &mut HashMap<TerminalHistoryKey, PendingHistoryWrite>,
    persisted: &mut HashMap<TerminalHistoryKey, String>,
    key: TerminalHistoryKey,
    payload: HistoryFlushPayload,
) {
    match payload {
        HistoryFlushPayload::History(history) => {
            pending.remove(&key);
            write_cached_history(persisted, &key, &history);
        }
        HistoryFlushPayload::None => {
            if let Some(write) = pending.remove(&key) {
                write_pending_history(persisted, &key, &write.session);
            }
        }
    }
}

fn handle_history_persist_message(
    pending: &mut HashMap<TerminalHistoryKey, PendingHistoryWrite>,
    persisted: &mut HashMap<TerminalHistoryKey, String>,
    message: HistoryPersistMessage,
) {
    match message {
        HistoryPersistMessage::Dirty {
            key,
            session,
            dirty_at,
        } => {
            pending.insert(key, PendingHistoryWrite { session, dirty_at });
        }
        HistoryPersistMessage::Flush { key, payload, ack } => {
            handle_history_flush(pending, persisted, key, payload);
            let _ = ack.send(());
        }
        HistoryPersistMessage::FlushThread { thread_id, ack } => {
            let keys: Vec<TerminalHistoryKey> = pending
                .keys()
                .filter(|key| key.0 == thread_id)
                .cloned()
                .collect();
            for key in keys {
                if let Some(write) = pending.remove(&key) {
                    write_pending_history(persisted, &key, &write.session);
                }
            }
            let _ = ack.send(());
        }
        HistoryPersistMessage::NotePersisted { key, history } => {
            persisted.insert(key, history);
        }
        HistoryPersistMessage::Release { key } => {
            persisted.remove(&key);
        }
        HistoryPersistMessage::ReleaseThread { thread_id } => {
            persisted.retain(|key, _| key.0 != thread_id);
        }
    }
}

fn terminal_history_persist_actor(rx: mpsc::Receiver<HistoryPersistMessage>) {
    let mut pending: HashMap<TerminalHistoryKey, PendingHistoryWrite> = HashMap::new();
    let mut persisted: HashMap<TerminalHistoryKey, String> = HashMap::new();
    loop {
        let now = Instant::now();
        let next_wait = pending
            .values()
            .map(|write| {
                write
                    .dirty_at
                    .checked_add(HISTORY_PERSIST_DEBOUNCE)
                    .unwrap_or(write.dirty_at)
                    .saturating_duration_since(now)
            })
            .min()
            .unwrap_or(Duration::from_millis(250));
        match rx.recv_timeout(next_wait) {
            Ok(first) => {
                handle_history_persist_message(&mut pending, &mut persisted, first);
                while let Ok(message) = rx.try_recv() {
                    handle_history_persist_message(&mut pending, &mut persisted, message);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        let now = Instant::now();
        let due: Vec<TerminalHistoryKey> = pending
            .iter()
            .filter(|(_, write)| {
                write
                    .dirty_at
                    .checked_add(HISTORY_PERSIST_DEBOUNCE)
                    .unwrap_or(write.dirty_at)
                    <= now
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in due {
            if let Some(write) = pending.remove(&key) {
                write_pending_history(&mut persisted, &key, &write.session);
            }
        }
    }
}

static HISTORY_PERSIST_TX: LazyLock<mpsc::Sender<HistoryPersistMessage>> = LazyLock::new(|| {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || terminal_history_persist_actor(rx));
    tx
});

fn queue_history_persist(session: &Arc<Session>) {
    // Authentication windows never persist scrollback upstream.
    if session.provider_auth_instance_id.is_some() {
        return;
    }
    let _ = HISTORY_PERSIST_TX.send(HistoryPersistMessage::Dirty {
        key: (session.thread_id.clone(), session.terminal_id.clone()),
        session: Arc::clone(session),
        dirty_at: Instant::now(),
    });
}

fn note_persisted_history(thread_id: &str, terminal_id: &str, history: &str) {
    let _ = HISTORY_PERSIST_TX.send(HistoryPersistMessage::NotePersisted {
        key: (thread_id.to_string(), terminal_id.to_string()),
        history: history.to_string(),
    });
}

fn release_persisted_history_cache(thread_id: &str, terminal_id: &str) {
    let _ = HISTORY_PERSIST_TX.send(HistoryPersistMessage::Release {
        key: (thread_id.to_string(), terminal_id.to_string()),
    });
}

fn release_thread_history_cache(thread_id: &str) {
    let _ = HISTORY_PERSIST_TX.send(HistoryPersistMessage::ReleaseThread {
        thread_id: thread_id.to_string(),
    });
}

fn flush_history_key(
    thread_id: &str,
    terminal_id: &str,
    payload: HistoryFlushPayload,
) -> Result<(), WsErr> {
    let (ack_tx, ack_rx) = mpsc::channel();
    HISTORY_PERSIST_TX
        .send(HistoryPersistMessage::Flush {
            key: (thread_id.to_string(), terminal_id.to_string()),
            payload,
            ack: ack_tx,
        })
        .map_err(|_| WsErr("terminal history persistence is unavailable".to_string(), None))?;
    ack_rx
        .recv()
        .map_err(|_| WsErr("terminal history persistence is unavailable".to_string(), None))
}

fn flush_thread_history(thread_id: &str) -> Result<(), WsErr> {
    let (ack_tx, ack_rx) = mpsc::channel();
    HISTORY_PERSIST_TX
        .send(HistoryPersistMessage::FlushThread {
            thread_id: thread_id.to_string(),
            ack: ack_tx,
        })
        .map_err(|_| WsErr("terminal history persistence is unavailable".to_string(), None))?;
    ack_rx
        .recv()
        .map_err(|_| WsErr("terminal history persistence is unavailable".to_string(), None))
}

fn persist_history_now(thread_id: &str, terminal_id: &str, history: String) -> Result<(), WsErr> {
    flush_history_key(
        thread_id,
        terminal_id,
        HistoryFlushPayload::History(history),
    )
}

fn sanitize_persisted_terminal_history(raw: &str) -> String {
    sanitize_terminal_history_chunk("", raw).visible_text
}

fn capped_persisted_history(raw: &str) -> String {
    cap_history_by_limits(
        &sanitize_persisted_terminal_history(raw),
        HISTORY_LINE_MAX,
        HISTORY_MAX,
    )
}

fn read_history_file_capped(path: &PathBuf) -> Result<Option<String>, WsErr> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(WsErr(
                format!("failed to read terminal history {}: {error}", path.display()),
                None,
            ));
        }
    };
    let capped = capped_persisted_history(&raw);
    if capped != raw {
        write_terminal_history_file(path, &capped).map_err(|error| {
            WsErr(
                format!("failed to repair terminal history {}: {error}", path.display()),
                None,
            )
        })?;
    }
    Ok(Some(capped))
}

fn read_persisted_history(thread_id: &str, terminal_id: &str) -> Result<String, WsErr> {
    flush_history_key(thread_id, terminal_id, HistoryFlushPayload::None)?;
    let path = terminal_history_path(thread_id, terminal_id);
    if let Some(history) = read_history_file_capped(&path)? {
        note_persisted_history(thread_id, terminal_id, &history);
        return Ok(history);
    }
    if terminal_id != DEFAULT_TERMINAL_ID {
        return Ok(String::new());
    }
    let legacy_path = legacy_terminal_history_path(thread_id);
    let Some(history) = read_history_file_capped(&legacy_path)? else {
        note_persisted_history(thread_id, terminal_id, "");
        return Ok(String::new());
    };
    write_terminal_history_file(&path, &history).map_err(|error| {
        WsErr(
            format!("failed to migrate terminal history {}: {error}", path.display()),
            None,
        )
    })?;
    let _ = std::fs::remove_file(&legacy_path);
    note_persisted_history(thread_id, terminal_id, &history);
    Ok(history)
}

fn delete_persisted_history(thread_id: &str, terminal_id: &str) {
    let _ = flush_history_key(thread_id, terminal_id, HistoryFlushPayload::None);
    release_persisted_history_cache(thread_id, terminal_id);
    let _ = std::fs::remove_file(terminal_history_path(thread_id, terminal_id));
    if terminal_id == DEFAULT_TERMINAL_ID {
        let _ = std::fs::remove_file(legacy_terminal_history_path(thread_id));
    }
}

fn delete_all_persisted_history_for_thread(thread_id: &str) {
    let _ = flush_thread_history(thread_id);
    release_thread_history_cache(thread_id);
    let thread_part = safe_thread_history_id(thread_id);
    let default_name = format!("{thread_part}.log");
    let legacy_name = format!("{}.log", legacy_safe_thread_history_id(thread_id));
    let scoped_prefix = format!("{thread_part}_");
    if let Ok(entries) = std::fs::read_dir(terminal_logs_dir()) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name == default_name || name == legacy_name || name.starts_with(&scoped_prefix) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

fn normalize_provider_output_signature(visible_text: &str) -> String {
    static CSI_PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").expect("valid CSI pattern")
    });
    static OSC_PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").expect("valid OSC pattern")
    });
    static DCS_PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"\x1b[P^_].*?(?:\x1b\\|\x07|\x9c)").expect("valid DCS pattern")
    });
    static CONTROL_PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"[\x00-\x1f\x7f]").expect("valid control pattern")
    });
    static WHITESPACE_PATTERN: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\s+").expect("valid whitespace pattern"));
    let without_csi = CSI_PATTERN.replace_all(visible_text, "");
    let without_osc = OSC_PATTERN.replace_all(&without_csi, "");
    let without_dcs = DCS_PATTERN.replace_all(&without_osc, "");
    let without_controls = CONTROL_PATTERN.replace_all(&without_dcs, "");
    let normalized = WHITESPACE_PATTERN.replace_all(&without_controls, " ");
    utf16_tail(normalized.trim(), 256)
}

fn agent_state_from_hook_event(event: &str) -> &'static str {
    match event {
        "PermissionRequest" => "attention",
        "Stop" => "review",
        _ => "running",
    }
}

fn consume_hook_events(session: &Arc<Session>, hook_events: &[String]) {
    let Some(latest_hook) = hook_events.last() else {
        return;
    };
    let _activity_guard = session
        .activity_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    session
        .managed_agent_observed
        .store(true, Ordering::Relaxed);
    let next_running = latest_hook != "Stop";
    let next_state = agent_state_from_hook_event(latest_hook);
    let current_detected = *session
        .detected_cli_kind
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let next_detected = if latest_hook == "Stop" {
        None
    } else {
        current_detected
    };
    let current_provider_observed = session
        .provider_descendant_observed
        .load(Ordering::Relaxed);
    let next_provider_observed = if latest_hook == "Stop" {
        false
    } else {
        current_provider_observed
    };
    let state_changed = session.managed_agent_running.load(Ordering::Relaxed) != next_running
        || *session
            .managed_agent_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            != Some(next_state)
        || current_detected != next_detected
        || current_provider_observed != next_provider_observed;
    if !state_changed {
        return;
    }
    session
        .managed_agent_running
        .store(next_running, Ordering::Relaxed);
    *session
        .managed_agent_state
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(next_state);
    *session
        .detected_cli_kind
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = next_detected;
    session
        .provider_descendant_observed
        .store(next_provider_observed, Ordering::Relaxed);
    session
        .has_running_subprocess
        .store(next_running, Ordering::Relaxed);
    *session
        .updated_at
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = now_iso();
    emit_activity_event(session);
}

fn append_output_history(session: &Arc<Session>, data: &str) {
    let pending = session
        .pending_history_control_sequence
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let sanitized = sanitize_terminal_history_chunk(&pending, data);
    *session
        .pending_history_control_sequence
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = sanitized.pending_control_sequence;
    consume_hook_events(session, &sanitized.hook_events);
    if sanitized.visible_text.is_empty() {
        return;
    }
    session
        .history
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .append(&sanitized.visible_text);
    let normalized_signature = normalize_provider_output_signature(&sanitized.visible_text);
    if !normalized_signature.is_empty() {
        let _activity_guard = session
            .activity_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let signature_changed = {
            let mut last_signature = session
                .last_output_signature
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if *last_signature == normalized_signature {
                false
            } else {
                *last_signature = normalized_signature;
                true
            }
        };
        if signature_changed {
            session.last_output_ms.store(now_ms(), Ordering::Relaxed);
            wake_activity_polling();
        }
    }
    queue_history_persist(session);
}

fn flush_output_batch(session: &Arc<Session>, emit_events: bool) {
    let mut batch = session
        .output_batch
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    process_output_batch(session, &mut batch, emit_events);
}

fn process_output_batch(session: &Arc<Session>, batch: &mut OutputBatch, emit_events: bool) {
    if batch.pending.is_empty() {
        return;
    }
    let bytes = std::mem::take(&mut batch.pending);
    batch.first_at = None;
    let mut byte_len = bytes.len();
    let data = batch.decoder.push(&bytes);
    if data.is_empty() {
        batch.deferred_decode_bytes += byte_len;
        return;
    }
    byte_len += std::mem::take(&mut batch.deferred_decode_bytes);
    session
        .mode_replay_tracker
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .feed(&data);
    append_output_history(session, &data);
    let sequence = session.output_seq.fetch_add(1, Ordering::Relaxed) + 1;
    if emit_events
        && session.stream_output.load(Ordering::Relaxed)
        && !session.retired.load(Ordering::Relaxed)
    {
        note_streamed_output(session, byte_len);
        session.emit(json!({
            "type": "output",
            "data": data,
            "byteLength": byte_len,
            "sequence": sequence,
        }));
    }
    session.output_batch.1.notify_all();
}

fn queue_output_bytes(session: &Session, bytes: &[u8]) {
    if session.retired.load(Ordering::Relaxed) {
        return;
    }
    let (lock, cvar) = &session.output_batch;
    let mut batch = lock.lock().unwrap_or_else(|e| e.into_inner());
    if batch.pending.is_empty() {
        batch.first_at = Some(Instant::now());
    }
    batch.pending.extend_from_slice(bytes);
    cvar.notify_one();
}

fn output_batch_ready(batch: &OutputBatch) -> bool {
    if batch.pending.is_empty() {
        return false;
    }
    batch.pending.len() >= OUTPUT_BATCH_MAX_BYTES
        || batch
            .first_at
            .map(|started| started.elapsed() >= OUTPUT_BATCH_MAX_LATENCY)
            .unwrap_or(true)
}

fn spawn_output_batcher(session: &Arc<Session>) {
    let batcher = Arc::clone(session);
    std::thread::spawn(move || {
        let (lock, cvar) = &batcher.output_batch;
        loop {
            let mut batch = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if batcher.retired.load(Ordering::Relaxed) {
                    process_output_batch(&batcher, &mut batch, false);
                    batcher.output_batcher_done.store(true, Ordering::Relaxed);
                    return;
                }
                if batch.closed {
                    process_output_batch(&batcher, &mut batch, true);
                    batcher.output_batcher_done.store(true, Ordering::Relaxed);
                    return;
                }
                if output_batch_ready(&batch) {
                    break;
                }
                if batch.pending.is_empty() {
                    batch = cvar.wait(batch).unwrap_or_else(|e| e.into_inner());
                } else {
                    let remaining = batch
                        .first_at
                        .and_then(|started| OUTPUT_BATCH_MAX_LATENCY.checked_sub(started.elapsed()))
                        .unwrap_or(OUTPUT_BATCH_MAX_LATENCY);
                    let (next, _) = cvar
                        .wait_timeout(batch, remaining)
                        .unwrap_or_else(|e| e.into_inner());
                    batch = next;
                }
            }
            process_output_batch(&batcher, &mut batch, true);
        }
    });
}

fn contains_cursor_position_query(tail: &[u8], bytes: &[u8]) -> bool {
    let mut combined = Vec::with_capacity(tail.len() + bytes.len());
    combined.extend_from_slice(tail);
    combined.extend_from_slice(bytes);
    combined.windows(4).any(|window| window == b"\x1b[6n")
}

fn query_tail(tail: &[u8], bytes: &[u8]) -> Vec<u8> {
    let mut combined = Vec::with_capacity(tail.len() + bytes.len());
    combined.extend_from_slice(tail);
    combined.extend_from_slice(bytes);
    let start = combined.len().saturating_sub(3);
    combined[start..].to_vec()
}

fn wait_for_output_buffer_capacity(session: &Session) {
    let (lock, cvar) = &session.output_batch;
    let mut batch = lock.lock().unwrap_or_else(|e| e.into_inner());
    while batch.pending.len() >= OUTPUT_BUFFER_HIGH_WATERMARK
        && !session.retired.load(Ordering::Relaxed)
    {
        let (next, _) = cvar
            .wait_timeout(batch, Duration::from_millis(50))
            .unwrap_or_else(|e| e.into_inner());
        batch = next;
    }
}

fn wait_for_output_ack(session: &Session) {
    if !session.output_ack_paused.load(Ordering::Relaxed) {
        return;
    }
    let (lock, cvar) = &session.output_ack_sync;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    while session.output_ack_paused.load(Ordering::Relaxed) && !session.retired.load(Ordering::Relaxed) {
        let (next, timeout) = cvar
            .wait_timeout(guard, OUTPUT_ACK_RESUME_TIMEOUT)
            .unwrap_or_else(|e| e.into_inner());
        guard = next;
        if timeout.timed_out() {
            // Match the upstream watchdog: a dead renderer must not leave the
            // PTY paused forever, even though this loses ACK backpressure.
            session.output_unacked_bytes.store(0, Ordering::Relaxed);
            session.output_ack_paused.store(false, Ordering::Relaxed);
        }
    }
}

fn note_streamed_output(session: &Session, bytes: usize) {
    let unacked = session
        .output_unacked_bytes
        .fetch_add(bytes as u64, Ordering::Relaxed)
        + bytes as u64;
    if unacked >= OUTPUT_ACK_HIGH_WATERMARK {
        session.output_ack_paused.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
thread_local! {
    static FORCE_SPAWN_FAILURE: std::cell::Cell<bool> = std::cell::Cell::new(false);
}

#[cfg(test)]
struct SpawnFailureGuard;

#[cfg(test)]
impl Drop for SpawnFailureGuard {
    fn drop(&mut self) {
        FORCE_SPAWN_FAILURE.with(|flag| flag.set(false));
    }
}

#[cfg(test)]
pub(crate) fn with_forced_spawn_failure<R>(f: impl FnOnce() -> R) -> R {
    FORCE_SPAWN_FAILURE.with(|flag| flag.set(true));
    let _guard = SpawnFailureGuard;
    f()
}

fn spawn(
    thread_id: &str,
    terminal_id: &str,
    cwd: &str,
    cols: u16,
    rows: u16,
    env: &[(String, String)],
    stream_output: bool,
    initial_history: &str,
    auth: Option<&crate::provider_auth::ProviderAuthLaunch>,
) -> Result<Arc<Session>, WsErr> {
    #[cfg(test)]
    if FORCE_SPAWN_FAILURE.with(std::cell::Cell::get) {
        return Err(WsErr(
            "spawn failed: forced test failure".to_string(),
            Some("TERMINAL_OPEN_FAILED"),
        ));
    }
    let pair = native_pty_system()
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| WsErr(format!("openpty failed: {e}"), Some("TERMINAL_OPEN_FAILED")))?;
    let windows = cfg!(target_os = "windows");
    let mut errors = Vec::new();
    let mut child = None;
    let mut startup_gate_required = false;
    // Provider authentication windows spawn the server-selected login entry
    // point instead of a shell, upstream `startSession` with a
    // `providerAuthInstanceId` session. The launch environment is already the
    // exact account boundary, so it replaces the inherited base env and no
    // runtime overlay applies.
    let auth_launch = auth.map(|launch| {
        (
            launch.command.clone(),
            launch.args.clone(),
            launch.cwd.clone(),
            launch.env.clone(),
        )
    });
    let shell_candidates: Vec<(String, Vec<String>)> = match &auth_launch {
        Some((command, args, _, _)) => vec![(command.clone(), args.clone())],
        None => shell_candidates()
            .into_iter()
            .map(|candidate| (candidate.shell, candidate.args))
            .collect(),
    };
    for (shell, args) in &shell_candidates {
        let mut cmd = CommandBuilder::new(shell);
        for arg in args {
            cmd.arg(arg);
        }
        let spawn_cwd = auth_launch
            .as_ref()
            .map(|(_, _, cwd, _)| cwd.as_str())
            .unwrap_or(cwd);
        cmd.cwd(spawn_cwd);
        let inherited_env: Vec<(String, String)> = match &auth_launch {
            Some((_, _, _, launch_env)) => launch_env.clone(),
            None => cmd
                .iter_full_env_as_str()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        };
        cmd.env_clear();
        let runtime_env: &[(String, String)] = if auth_launch.is_some() { &[] } else { env };
        for (key, value) in terminal_spawn_env(&inherited_env, runtime_env, terminal_id, windows) {
            cmd.env(key, value);
        }
        match pair.slave.spawn_command(cmd) {
            Ok(spawned) => {
                child = Some(spawned);
                startup_gate_required =
                    auth_launch.is_none() && shell_requires_cursor_handshake(shell, windows);
                break;
            }
            Err(error) => errors.push(format!("{shell}: {error}")),
        }
    }
    let child = child.ok_or_else(|| {
        WsErr(
            format!("spawn failed: {}", errors.join("; ")),
            Some("TERMINAL_OPEN_FAILED"),
        )
    })?;
    let mut child = child;
    let pid = child.process_id().unwrap_or(0);
    let mut reader = match pair.master.try_clone_reader() {
        Ok(reader) => reader,
        Err(error) => {
            let _ = child.kill();
            return Err(WsErr(
                format!("pty reader failed: {error}"),
                Some("TERMINAL_OPEN_FAILED"),
            ));
        }
    };
    let writer = match pair.master.take_writer() {
        Ok(writer) => writer,
        Err(error) => {
            let _ = child.kill();
            return Err(WsErr(
                format!("pty writer failed: {error}"),
                Some("TERMINAL_OPEN_FAILED"),
            ));
        }
    };
    let session = Arc::new(Session {
        thread_id: thread_id.to_string(),
        terminal_id: terminal_id.to_string(),
        cwd: Mutex::new(
            auth_launch
                .as_ref()
                .map(|(_, _, cwd, _)| cwd.clone())
                .unwrap_or_else(|| cwd.to_string()),
        ),
        env: Mutex::new(env.to_vec()),
        cols: Mutex::new(cols),
        rows: Mutex::new(rows),
        master: Mutex::new(Some(pair.master)),
        writer: Mutex::new(Some(writer)),
        child: Mutex::new(Some(child)),
        startup_input: Mutex::new(StartupInputGate {
            awaiting_cursor_handshake: startup_gate_required,
            pending: Vec::new(),
        }),
        pid,
        history: Mutex::new(TerminalHistoryBuffer::from_string(
            initial_history,
            HISTORY_LINE_MAX,
            HISTORY_MAX,
        )),
        pending_history_control_sequence: Mutex::new(String::new()),
        status: Mutex::new("running"),
        exit: Mutex::new((None, None)),
        stream_output: AtomicBool::new(stream_output),
        provider_auth_instance_id: auth.map(|launch| launch.instance_id.clone()),
        retired: AtomicBool::new(false),
        output_unacked_bytes: AtomicU64::new(0),
        output_ack_paused: AtomicBool::new(false),
        output_ack_sync: (Mutex::new(()), Condvar::new()),
        output_batch: (Mutex::new(OutputBatch::default()), Condvar::new()),
        output_seq: AtomicU64::new(0),
        output_reader_closed: AtomicBool::new(false),
        output_batcher_done: AtomicBool::new(false),
        terminal_mirror: Mutex::new(terminal_mirror(cols, rows)),
        mode_replay_tracker: Mutex::new(ModeReplayTracker::default()),
        has_running_subprocess: AtomicBool::new(false),
        activity_lock: Mutex::new(()),
        managed_agent_running: AtomicBool::new(false),
        managed_agent_state: Mutex::new(None),
        managed_agent_observed: AtomicBool::new(false),
        pending_input_buffer: Mutex::new(String::new()),
        detected_cli_kind: Mutex::new(terminal_cli_kind_from_runtime_env(env)),
        provider_descendant_observed: AtomicBool::new(false),
        last_input_ms: AtomicU64::new(0),
        last_output_ms: AtomicU64::new(0),
        last_output_signature: Mutex::new(String::new()),
        updated_at: Mutex::new(now_iso()),
        last_opened_at: Mutex::new(crate::todo::iso_now_ms()),
    });
    spawn_output_batcher(&session);
    // Drain the pty into output batches on a dedicated thread. Decoding,
    // history, and live events happen in the batcher so xterm-style output
    // coalescing does not depend on blocking reads timing out.
    let drain = Arc::clone(&session);
    std::thread::spawn(move || {
        let mut buf = [0u8; 16_384];
        let mut cpr_tail = Vec::new();
        loop {
            wait_for_output_ack(&drain);
            wait_for_output_buffer_capacity(&drain);
            if drain.retired.load(Ordering::Relaxed) {
                break;
            }
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let bytes = &buf[..n];
                    if let Ok(mut mirror) = drain.terminal_mirror.lock() {
                        mirror.process(bytes);
                    }
                    // Interactive PowerShell/PSReadLine asks for the cursor position
                    // before printing its first prompt. Answer from the mirrored
                    // terminal screen, as xterm.js does upstream.
                    if contains_cursor_position_query(&cpr_tail, bytes) {
                        let (row, col) = drain
                            .terminal_mirror
                            .lock()
                            .map(|mirror| mirror.screen().cursor_position())
                            .unwrap_or((0, 0));
                        if let Ok(mut writer) = drain.writer.lock() {
                            if let Some(writer) = writer.as_mut() {
                                let response = format!("\x1b[{};{}R", row + 1, col + 1);
                                let _ = complete_cursor_handshake_write(
                                    &mut **writer,
                                    &drain.startup_input,
                                    response.as_bytes(),
                                );
                            }
                        }
                    }
                    cpr_tail = query_tail(&cpr_tail, bytes);
                    queue_output_bytes(&drain, bytes);
                }
            }
        }
        let (lock, cvar) = &drain.output_batch;
        let mut batch = lock.lock().unwrap_or_else(|e| e.into_inner());
        batch.closed = true;
        drain.output_reader_closed.store(true, Ordering::Relaxed);
        cvar.notify_one();
    });
    // Watch the child; on exit mark status and broadcast `exited`. Poll
    // `try_wait` so the `child` lock is never held across the process's
    // lifetime — `close`/`restart` need it to kill.
    let watch = Arc::clone(&session);
    std::thread::spawn(move || {
        let code = loop {
            {
                let mut child = watch.child.lock().unwrap_or_else(|e| e.into_inner());
                let Some(child) = child.as_mut() else {
                    break None;
                };
                if let Ok(Some(status)) = child.try_wait() {
                    break Some(status.exit_code() as i64);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        // Let the PTY reader reach EOF and the batcher flush the terminal's
        // final output before publishing `exited`. Output batching may hold a
        // chunk for up to 50 ms; without this ordering the renderer can close
        // its emulator and then recreate it with the trailing output event.
        let wait_started = Instant::now();
        while !(watch.output_reader_closed.load(Ordering::Relaxed)
            && watch.output_batcher_done.load(Ordering::Relaxed))
            && wait_started.elapsed() < Duration::from_millis(250)
        {
            watch.output_batch.1.notify_all();
            std::thread::sleep(Duration::from_millis(10));
        }
        if watch.retired.load(Ordering::Relaxed) {
            return;
        }
        {
            let _activity_guard = watch
                .activity_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            watch
                .has_running_subprocess
                .store(false, Ordering::Relaxed);
            *watch
                .detected_cli_kind
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            watch
                .provider_descendant_observed
                .store(false, Ordering::Relaxed);
            watch.last_input_ms.store(0, Ordering::Relaxed);
            watch.last_output_ms.store(0, Ordering::Relaxed);
            watch
                .last_output_signature
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            watch
                .managed_agent_running
                .store(false, Ordering::Relaxed);
            *watch
                .managed_agent_state
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            watch
                .managed_agent_observed
                .store(false, Ordering::Relaxed);
        }
        *watch.exit.lock().unwrap_or_else(|e| e.into_inner()) = (code, None);
        *watch.status.lock().unwrap_or_else(|e| e.into_inner()) = "exited";
        *watch
            .pending_history_control_sequence
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = String::new();
        *watch
            .mode_replay_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = ModeReplayTracker::default();
        // Upstream drops the process handle when the PTY exits. Keeping a dead
        // writer/master alive made later writes and resizes look acceptable and
        // could make a close target a recycled pid.
        *watch.child.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *watch.writer.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *watch.master.lock().unwrap_or_else(|e| e.into_inner()) = None;
        watch.emit(json!({"type": "exited", "exitCode": code.map(Value::from).unwrap_or(Value::Null), "exitSignal": Value::Null}));
        evict_inactive_sessions_if_needed();
    });
    // Retire any session already occupying this key before replacing it.
    store_session(Arc::clone(&session));
    ensure_activity_polling();
    Ok(session)
}

fn terminal_error() -> WsErr {
    WsErr(
        "terminal operation failed".to_string(),
        Some("TERMINAL_FAILED"),
    )
}

/// Upstream `write`/`resize` reject a session that has no live process. A
/// registered spawn failure keeps its snapshot but cannot accept input.
fn terminal_not_running(session: &Session) -> WsErr {
    WsErr(
        format!("Terminal is not running: {}", session.key()),
        Some("TERMINAL_NOT_RUNNING"),
    )
}

pub fn handle(tag: &str, payload: &Value) -> Result<Option<Value>, WsErr> {
    match tag {
        "terminal.open" => {
            let (thread_id, terminal_id) = session_key(payload)?;
            let thread_lock = terminal_thread_lock(&thread_id);
            let _thread_guard = thread_lock.lock().unwrap_or_else(|e| e.into_inner());
            let cwd = string_field(payload, "cwd")?.to_string();
            validate_cwd(&cwd)?;
            let cols = dim(payload, "cols", MIN_COLS, MAX_COLS, DEFAULT_OPEN_COLS)?;
            let rows = dim(payload, "rows", MIN_ROWS, MAX_ROWS, DEFAULT_OPEN_ROWS)?;
            let env = terminal_runtime_env(payload);
            let key = terminal_session_map_key(&thread_id, &terminal_id);
            let existing = STORE
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key)
                .cloned();
            let auth_instance_id = payload
                .get("providerAuthInstanceId")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            // Upstream: a terminal is bound at creation to at most one account;
            // reopening it for a different sign-in attempt is rejected.
            if let Some(existing) = existing.as_ref() {
                if existing.provider_auth_instance_id != auth_instance_id {
                    return Err(WsErr(
                        "A terminal cannot switch its authentication account.".to_string(),
                        Some("TERMINAL_FAILED"),
                    ));
                }
                // Reconnecting an authentication window preserves a finished
                // login; it must never start another login, even after the
                // process exits.
                if existing.provider_auth_instance_id.is_some() {
                    let auth_running =
                        *existing.status.lock().unwrap_or_else(|e| e.into_inner()) == "running";
                    if auth_running {
                        let target_cols = if payload.get("cols").is_some() {
                            cols
                        } else {
                            *existing.cols.lock().unwrap_or_else(|e| e.into_inner())
                        };
                        let target_rows = if payload.get("rows").is_some() {
                            rows
                        } else {
                            *existing.rows.lock().unwrap_or_else(|e| e.into_inner())
                        };
                        let current = (
                            *existing.cols.lock().unwrap_or_else(|e| e.into_inner()),
                            *existing.rows.lock().unwrap_or_else(|e| e.into_inner()),
                        );
                        if current != (target_cols, target_rows) {
                            if let Some(master) = existing
                                .master
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .as_mut()
                            {
                                let _ = master.resize(PtySize {
                                    rows: target_rows,
                                    cols: target_cols,
                                    pixel_width: 0,
                                    pixel_height: 0,
                                });
                            }
                            *existing.cols.lock().unwrap_or_else(|e| e.into_inner()) = target_cols;
                            *existing.rows.lock().unwrap_or_else(|e| e.into_inner()) = target_rows;
                        }
                    }
                    *existing
                        .last_opened_at
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = crate::todo::iso_now_ms();
                    flush_output_batch(existing, true);
                    return Ok(Some(existing.snapshot()));
                }
            }
            // Retrying a non-running session keeps its previous headless mode
            // unless the caller explicitly overrides it, like upstream `open`.
            let stream = payload
                .get("streamOutput")
                .and_then(|v| v.as_bool())
                .unwrap_or_else(|| {
                    existing
                        .as_ref()
                        .map(|session| session.stream_output.load(Ordering::Relaxed))
                        .unwrap_or(true)
                });
            let had_existing = existing.is_some();
            if let Some(existing) = existing {
                let running = *existing.status.lock().unwrap_or_else(|e| e.into_inner()) == "running";
                if running {
                    // Renderer reattach/reconcile must never SIGTERM a live shell or agent.
                    // Upstream preserves the original cwd/env for a running PTY, updates
                    // streaming/ack ownership, and only resizes when dimensions changed.
                    if payload.get("streamOutput").is_some() {
                        existing.stream_output.store(stream, Ordering::Relaxed);
                        existing.output_unacked_bytes.store(0, Ordering::Relaxed);
                        existing.output_ack_paused.store(false, Ordering::Relaxed);
                        existing.output_ack_sync.1.notify_all();
                    }
                    let target_cols = if payload.get("cols").is_some() {
                        cols
                    } else {
                        *existing.cols.lock().unwrap_or_else(|e| e.into_inner())
                    };
                    let target_rows = if payload.get("rows").is_some() {
                        rows
                    } else {
                        *existing.rows.lock().unwrap_or_else(|e| e.into_inner())
                    };
                    let current = (
                        *existing.cols.lock().unwrap_or_else(|e| e.into_inner()),
                        *existing.rows.lock().unwrap_or_else(|e| e.into_inner()),
                    );
                    if current != (target_cols, target_rows) {
                        {
                            let mut master =
                                existing.master.lock().unwrap_or_else(|e| e.into_inner());
                            master
                                .as_mut()
                                .ok_or_else(terminal_error)?
                                .resize(PtySize {
                                    rows: target_rows,
                                    cols: target_cols,
                                    pixel_width: 0,
                                    pixel_height: 0,
                                })
                                .map_err(|_| terminal_error())?;
                        }
                        *existing.cols.lock().unwrap_or_else(|e| e.into_inner()) = target_cols;
                        *existing.rows.lock().unwrap_or_else(|e| e.into_inner()) = target_rows;
                        if let Ok(mut mirror) = existing.terminal_mirror.lock() {
                            mirror.set_size(
                                std::num::NonZeroU16::new(target_rows).unwrap_or(std::num::NonZeroU16::MIN),
                                std::num::NonZeroU16::new(target_cols).unwrap_or(std::num::NonZeroU16::MIN),
                            );
                        }
                        existing
                            .mode_replay_tracker
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .resize(target_cols, target_rows);
                    }
                    *existing.updated_at.lock().unwrap_or_else(|e| e.into_inner()) = now_iso();
                    *existing
                        .last_opened_at
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = crate::todo::iso_now_ms();
                    flush_output_batch(&existing, true);
                    return Ok(Some(existing.snapshot()));
                }
            }
            retire_stored_session(&key);
            let auth_launch = match auth_instance_id.as_deref() {
                Some(instance_id) => Some(
                    crate::provider_auth::resolve_provider_authentication_launch(instance_id)
                        .map_err(|message| WsErr(message, Some("TERMINAL_FAILED")))?,
                ),
                None => None,
            };
            // Authentication windows never restore or persist scrollback:
            // login output is transient and may contain account secrets.
            let initial_history = if auth_launch.is_some() {
                String::new()
            } else if had_existing {
                persist_history_now(&thread_id, &terminal_id, String::new())?;
                String::new()
            } else {
                read_persisted_history(&thread_id, &terminal_id)?
            };
            match spawn(
                &thread_id,
                &terminal_id,
                &cwd,
                cols,
                rows,
                &env,
                stream,
                &initial_history,
                auth_launch.as_ref(),
            ) {
                Ok(session) => {
                    session.emit(json!({"type": "started", "snapshot": session.snapshot()}));
                    if session
                        .detected_cli_kind
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_some()
                    {
                        emit_activity_event(&session);
                    }
                    Ok(Some(session.snapshot()))
                }
                // Upstream `startSession` keeps the failed session registered
                // with `status: "error"` and still resolves `open` with its
                // snapshot; the error event is the failure signal.
                Err(error) => Ok(Some(
                    register_start_failure(
                        &thread_id,
                        &terminal_id,
                        &cwd,
                        cols,
                        rows,
                        &env,
                        stream,
                        &initial_history,
                        &error,
                        auth_instance_id.as_deref(),
                    )
                    .snapshot(),
                )),
            }
        }
        "terminal.restart" => {
            let (thread_id, terminal_id) = session_key(payload)?;
            let thread_lock = terminal_thread_lock(&thread_id);
            let _thread_guard = thread_lock.lock().unwrap_or_else(|e| e.into_inner());
            let cwd = string_field(payload, "cwd")?.to_string();
            validate_cwd(&cwd)?;
            let cols = required_dim(payload, "cols", MIN_COLS, MAX_COLS)?;
            let rows = required_dim(payload, "rows", MIN_ROWS, MAX_ROWS)?;
            let env = terminal_runtime_env(payload);
            let key = terminal_session_map_key(&thread_id, &terminal_id);
            // Upstream `restart` creates and starts a missing session instead of
            // rejecting it, and a fresh restart streams like a normal open while
            // an existing session keeps the mode it was opened with.
            let stream = STORE
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key)
                .map(|session| session.stream_output.load(Ordering::Relaxed))
                .unwrap_or(true);
            if STORE
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key)
                .is_some_and(|session| session.provider_auth_instance_id.is_some())
            {
                return Err(WsErr(
                    "Close this authentication window and start a new sign-in attempt.".to_string(),
                    Some("TERMINAL_FAILED"),
                ));
            }
            retire_stored_session(&key);
            persist_history_now(&thread_id, &terminal_id, String::new())?;
            match spawn(&thread_id, &terminal_id, &cwd, cols, rows, &env, stream, "", None) {
                Ok(fresh) => {
                    fresh.emit(json!({"type": "restarted", "snapshot": fresh.snapshot()}));
                    if fresh
                        .detected_cli_kind
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_some()
                    {
                        emit_activity_event(&fresh);
                    }
                    Ok(Some(fresh.snapshot()))
                }
                Err(error) => Ok(Some(
                    register_start_failure(
                        &thread_id,
                        &terminal_id,
                        &cwd,
                        cols,
                        rows,
                        &env,
                        stream,
                        "",
                        &error,
                        None,
                    )
                    .snapshot(),
                )),
            }
        }
        "terminal.write" => {
            let only_if_idle = payload
                .get("onlyIfIdle")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let thread_lock = if only_if_idle {
                Some(terminal_thread_lock(string_field(payload, "threadId")?))
            } else {
                None
            };
            let _thread_guard = thread_lock
                .as_ref()
                .map(|lock| lock.lock().unwrap_or_else(|e| e.into_inner()));
            let session = find_session(payload)?;
            let data = payload
                .get("data")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty() && s.len() <= WRITE_MAX)
                .ok_or_else(|| {
                    WsErr(
                        format!(
                            "data must be a non-empty string of at most {WRITE_MAX} characters"
                        ),
                        Some("VALIDATION"),
                    )
                })?;
            if only_if_idle
                && *session.status.lock().unwrap_or_else(|e| e.into_inner()) == "running"
                && session_activity_busy(&session, now_ms())
            {
                return Err(WsErr("terminal is busy".to_string(), Some("TERMINAL_BUSY")));
            }
            let status = *session.status.lock().unwrap_or_else(|e| e.into_inner());
            if status == "exited" {
                // Upstream treats input for an exited terminal as a silent no-op.
                return Ok(None);
            }
            if status != "running" {
                return Err(terminal_not_running(&session));
            }
            let mut w = session.writer.lock().unwrap_or_else(|e| e.into_inner());
            let Some(w) = w.as_mut() else {
                return Err(terminal_not_running(&session));
            };
            {
                let _activity_guard = session
                    .activity_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                consume_session_input_identity(&session, data);
                session.last_input_ms.store(now_ms(), Ordering::Relaxed);
            }
            gated_input_write(&mut **w, &session.startup_input, data.as_bytes())
                .map_err(|_| terminal_error())?;
            wake_activity_polling();
            Ok(None)
        }
        "terminal.ackOutput" => {
            let session = find_session(payload)?;
            let bytes = payload
                .get("bytes")
                .and_then(|v| v.as_u64())
                .filter(|b| *b >= 1 && *b <= ACK_MAX)
                .ok_or_else(|| {
                    WsErr(
                        format!("bytes must be an integer between 1 and {ACK_MAX}"),
                        Some("VALIDATION"),
                    )
                })?;
            let mut current = session.output_unacked_bytes.load(Ordering::Relaxed);
            loop {
                let next = current.saturating_sub(bytes);
                match session.output_unacked_bytes.compare_exchange(
                    current,
                    next,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        if next <= OUTPUT_ACK_LOW_WATERMARK {
                            session.output_ack_paused.store(false, Ordering::Relaxed);
                            session.output_ack_sync.1.notify_all();
                        }
                        break;
                    }
                    Err(actual) => current = actual,
                }
            }
            Ok(None)
        }
        "terminal.resize" => {
            let session = find_session(payload)?;
            let cols = required_dim(payload, "cols", MIN_COLS, MAX_COLS)?;
            let rows = required_dim(payload, "rows", MIN_ROWS, MAX_ROWS)?;
            if *session.status.lock().unwrap_or_else(|e| e.into_inner()) != "running" {
                return Err(terminal_not_running(&session));
            }
            {
                let mut master = session.master.lock().unwrap_or_else(|e| e.into_inner());
                master
                    .as_mut()
                    .ok_or_else(|| terminal_not_running(&session))?
                    .resize(PtySize {
                        rows,
                        cols,
                        pixel_width: 0,
                        pixel_height: 0,
                    })
                    .map_err(|_| terminal_error())?;
            }
            *session.cols.lock().unwrap_or_else(|e| e.into_inner()) = cols;
            *session.rows.lock().unwrap_or_else(|e| e.into_inner()) = rows;
            if let Ok(mut mirror) = session.terminal_mirror.lock() {
                mirror.set_size(
                    std::num::NonZeroU16::new(rows).unwrap_or(std::num::NonZeroU16::MIN),
                    std::num::NonZeroU16::new(cols).unwrap_or(std::num::NonZeroU16::MIN),
                );
            }
            session
                .mode_replay_tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .resize(cols, rows);
            Ok(None)
        }
        "terminal.clear" => {
            let thread_lock = terminal_thread_lock(string_field(payload, "threadId")?);
            let _thread_guard = thread_lock.lock().unwrap_or_else(|e| e.into_inner());
            let session = find_session(payload)?;
            session
                .history
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reset();
            *session
                .pending_history_control_sequence
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = String::new();
            *session
                .pending_input_buffer
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = String::new();
            session
                .provider_descendant_observed
                .store(false, Ordering::Relaxed);
            session
                .managed_agent_running
                .store(false, Ordering::Relaxed);
            *session
                .managed_agent_state
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            session
                .managed_agent_observed
                .store(false, Ordering::Relaxed);
            if let Ok(mut mirror) = session.terminal_mirror.lock() {
                mirror.process(b"[H[2J[3J");
            }
            persist_history_now(&session.thread_id, &session.terminal_id, String::new())?;
            session.emit(json!({"type": "cleared"}));
            Ok(None)
        }
        "terminal.close" => {
            let thread_id = string_field(payload, "threadId")?.to_string();
            let thread_lock = terminal_thread_lock(&thread_id);
            let _thread_guard = thread_lock.lock().unwrap_or_else(|e| e.into_inner());
            let only_if_idle = payload
                .get("onlyIfIdle")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let delete_history = payload
                .get("deleteHistory")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            // Upstream `close`: no `terminalId` closes every session the thread
            // owns; an idle-only close needs one explicit id to inspect.
            let Some(terminal_id) = present_terminal_id(payload) else {
                if only_if_idle {
                    return Err(WsErr(
                        "An idle-only close requires a terminalId.".to_string(),
                        Some("VALIDATION"),
                    ));
                }
                close_thread_sessions_for_thread(&thread_id, delete_history);
                return Ok(None);
            };
            let key = terminal_session_map_key(&thread_id, &terminal_id);
            let session = STORE
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&key);
            // Upstream `closeSession` treats a missing session as a silent no-op.
            let Some(session) = session else {
                return Ok(None);
            };
            let running = *session.status.lock().unwrap_or_else(|e| e.into_inner()) == "running";
            let busy = only_if_idle
                && running
                && {
                    let inspection_started = now_ms();
                    session_activity_busy(&session, inspection_started)
                };
            if busy {
                STORE
                    .sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(key, Arc::clone(&session));
                return Err(WsErr("terminal is busy".to_string(), Some("TERMINAL_BUSY")));
            }
            retire_session(&session, delete_history);
            Ok(None)
        }
        _ => Err(WsErr(format!("unknown terminal method: {tag}"), None)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_replay_tracks_kitty_keyboard_across_large_output_and_split_feeds() {
        let mut tracker = ModeReplayTracker::default();
        assert_eq!(tracker.build_preamble(), "");
        tracker.feed("\u{1b}[");
        tracker.feed(">7");
        tracker.feed("u");
        tracker.resize(80, 24);
        tracker.resize(160, 48);
        for _ in 0..100 {
            tracker.feed(&"x".repeat(2048));
        }
        assert_eq!(tracker.build_preamble(), "\u{1b}[=7;1u");
        tracker.feed("\u{1b}[<u");
        assert_eq!(tracker.build_preamble(), "");
        tracker.feed("\u{1b}[>7u");
        tracker.feed("\u{1b}[=0;1u");
        assert_eq!(tracker.build_preamble(), "");
    }

    #[test]
    fn mode_replay_tracks_input_modes_and_omits_mouse_modes() {
        let mut tracker = ModeReplayTracker::default();
        tracker.feed("\u{1b}[?2004h\u{1b}[?1004h\u{1b}[?1002h\u{1b}[?25l");
        let preamble = tracker.build_preamble();
        assert!(preamble.contains("\u{1b}[?2004h"));
        assert!(preamble.contains("\u{1b}[?1004h"));
        assert!(preamble.contains("\u{1b}[?25l"));
        tracker.feed("\u{1b}[?2004l");
        assert!(!tracker.build_preamble().contains("?2004"));
        tracker.feed("\u{1b}[?2004h");
        tracker.feed("\u{1b}c");
        assert_eq!(tracker.build_preamble(), "");

        let mut tracker = ModeReplayTracker::default();
        tracker.feed("\u{1b}[?9h\u{1b}[?1000h\u{1b}[?1002h\u{1b}[?1003h");
        let preamble = tracker.build_preamble();
        assert!(!preamble.contains("?9h"));
        assert!(!preamble.contains("?1000h"));
        assert!(!preamble.contains("?1002h"));
        assert!(!preamble.contains("?1003h"));
    }

    #[test]
    fn mode_replay_preamble_matches_upstream_order_and_private_modes() {
        let mut tracker = ModeReplayTracker::default();
        tracker.feed("\u{1b}[?1h\u{1b}[?66h\u{1b}[?2004h\u{1b}[4h\u{1b}[?6h\u{1b}[?45h\u{1b}[?1004h\u{1b}[?7l\u{1b}[?25l\u{1b}[>7u");
        assert_eq!(
            tracker.build_preamble(),
            "\u{1b}[?1h\u{1b}[?66h\u{1b}[?2004h\u{1b}[4h\u{1b}[?6h\u{1b}[?45h\u{1b}[?1004h\u{1b}[?7l\u{1b}[?25l\u{1b}[=7;1u"
        );
    }

    #[test]
    fn output_batches_feed_mode_replay_before_snapshots() {
        let session = Session::errored(
            "terminal-mode-replay-snapshot",
            "default",
            &std::env::temp_dir().to_string_lossy(),
            120,
            30,
            &[],
            false,
            "",
            None,
        );
        *session.status.lock().unwrap_or_else(|e| e.into_inner()) = "running";
        let mut batch = OutputBatch::default();
        batch.pending.extend_from_slice("\u{1b}[>7u".as_bytes());
        process_output_batch(&session, &mut batch, false);
        let snapshot = session.snapshot();
        assert_eq!(snapshot["replayPreamble"], json!("\u{1b}[=7;1u"));
        *session.status.lock().unwrap_or_else(|e| e.into_inner()) = "exited";
        let snapshot = session.snapshot();
        assert!(snapshot.get("replayPreamble").is_none());
    }

    #[test]
    fn terminal_command_titles_match_upstream_rules() {
        assert_eq!(
            derive_terminal_command_identity("codex --model gpt-5.4").map(|(_, title)| title),
            Some("Codex CLI".to_string())
        );
        assert_eq!(
            derive_terminal_command_identity("claude code").map(|(_, title)| title),
            Some("Claude Code".to_string())
        );
        assert_eq!(
            derive_terminal_command_identity("git push origin main").map(|(_, title)| title),
            Some("git push".to_string())
        );
        assert_eq!(
            derive_terminal_command_identity("npm run dev -- --token secret")
                .map(|(_, title)| title),
            Some("npm run dev".to_string())
        );
        assert!(derive_terminal_command_identity("   ").is_none());
        assert!(derive_terminal_command_identity("cd /repo/project").is_none());
    }

    #[test]
    fn terminal_title_input_buffers_until_enter_and_handles_editing() {
        let (buffer, title) = consume_terminal_title_input("", "git pu");
        assert_eq!(buffer, "git pu");
        assert_eq!(title, None);
        let (buffer, title) = consume_terminal_title_input(&buffer, "sh origin main\r");
        assert_eq!(buffer, "");
        assert_eq!(title, Some("git push".to_string()));

        let (buffer, title) = consume_terminal_title_input("", "git ps\u{7f}u");
        assert_eq!(buffer, "git pu");
        assert_eq!(title, None);
        let (_, title) = consume_terminal_title_input(&buffer, "sh\r");
        assert_eq!(title, Some("git push".to_string()));

        let (unchanged, title) = consume_terminal_title_input("git status", "\u{1b}[C");
        assert_eq!(unchanged, "git status");
        assert_eq!(title, None);
    }

    #[test]
    fn terminal_title_tracker_only_renames_generic_threads() {
        let thread_id = unique_thread_id("terminal-title-tracker");
        reset_terminal_title_buffer(&thread_id, None);
        assert_eq!(
            consume_terminal_title_write(
                &thread_id,
                "default",
                Some(GENERIC_TERMINAL_THREAD_TITLE),
                "codex --model gpt-5.4\r",
            ),
            Some("Codex CLI".to_string())
        );
        assert_eq!(
            consume_terminal_title_write(
                &thread_id,
                "default",
                Some("Manual rename"),
                "git push origin main\r",
            ),
            None
        );
        reset_terminal_title_buffer(&thread_id, None);
    }

    #[test]
    fn terminal_write_auto_renames_generic_thread_once() {
        let state = crate::orchestration_engine::TestState::new("terminal-title");
        let thread_id = unique_thread_id("terminal-title-rename");
        reset_terminal_title_buffer(&thread_id, None);
        let conn = state.conn();
        conn.execute(
            "INSERT INTO projection_threads \
             (thread_id, project_id, title, created_at, updated_at) \
             VALUES (?1, 'terminal-title-project', 'New terminal', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            rusqlite::params![thread_id],
        )
        .expect("insert generic terminal thread");
        drop(conn);

        maybe_auto_rename_terminal_thread(&thread_id, "default", "git push origin main\r");

        let conn = crate::orchestration_engine::open_state_rw_pub().expect("reopen state");
        let title: String = conn
            .query_row(
                "SELECT title FROM projection_threads WHERE thread_id = ?1",
                rusqlite::params![thread_id],
                |row| row.get(0),
            )
            .expect("read renamed title");
        assert_eq!(title, "git push");
        reset_terminal_title_buffer(&thread_id, None);
    }

    #[test]
    fn windows_shell_candidates_match_upstream_fallback_order() {
        let candidates = resolve_shell_candidates(
            true,
            Some("powershell.exe"),
            Some("/bin/zsh"),
            Some(r"C:\Windows\System32\cmd.exe"),
        );
        assert_eq!(candidates[0].shell, "powershell.exe");
        assert_eq!(candidates[1].shell, r"C:\Windows\System32\cmd.exe");
        assert_eq!(candidates[2].shell, "cmd.exe");
        assert!(candidates.iter().all(|candidate| candidate.args.is_empty()));
    }

    #[test]
    fn unix_shell_candidates_normalize_zsh_and_keep_fallbacks() {
        let candidates = resolve_shell_candidates(
            false,
            Some("\"/bin/zsh\" -f"),
            Some("/bin/bash"),
            None,
        );
        assert_eq!(candidates[0].shell, "/bin/zsh");
        assert_eq!(candidates[0].args, vec!["-l", "-o", "nopromptsp"]);
        assert!(candidates.iter().any(|candidate| candidate.shell == "/bin/bash"));
        assert!(candidates.iter().any(|candidate| candidate.shell == "sh"));
    }

    #[test]
    fn shell_candidate_dedupes_identical_commands() {
        let candidates = resolve_shell_candidates(
            true,
            Some("powershell.exe"),
            None,
            Some("powershell.exe"),
        );
        assert_eq!(
            candidates.iter().filter(|candidate| candidate.shell == "powershell.exe").count(),
            1,
        );
    }

    #[test]
    fn shell_leaf_process_is_not_terminal_activity() {
        let children = ProcessChildrenMap::from([(
            10,
            vec![ProcessNode {
                pid: 11,
                command: r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe".into(),
            }],
        )]);
        let activity = inspect_subprocess_activity(10, &children);
        assert!(!activity.has_running_subprocess);
    }

    #[test]
    fn non_shell_child_process_is_terminal_activity() {
        let children = ProcessChildrenMap::from([(
            10,
            vec![ProcessNode {
                pid: 11,
                command: r"C:\Python312\python.exe".into(),
            }],
        )]);
        let activity = inspect_subprocess_activity(10, &children);
        assert!(activity.has_running_subprocess);
    }

    #[test]
    fn shell_wrapper_is_busy_when_it_has_a_non_shell_child() {
        let children = ProcessChildrenMap::from([
            (
                10,
                vec![ProcessNode {
                    pid: 11,
                    command: "cmd.exe".into(),
                }],
            ),
            (
                11,
                vec![ProcessNode {
                    pid: 12,
                    command: "node.exe server.js".into(),
                }],
            ),
        ]);
        let activity = inspect_subprocess_activity(10, &children);
        assert!(activity.has_running_subprocess);
    }

    #[test]
    fn process_activity_detects_provider_cli_kind() {
        let children = ProcessChildrenMap::from([(
            10,
            vec![ProcessNode {
                pid: 11,
                command: r"C:\Users\me\AppData\Roaming\npm\codex.cmd".into(),
            }],
        )]);
        let activity = inspect_subprocess_activity(10, &children);
        assert!(activity.has_running_subprocess);
        assert_eq!(activity.cli_kind, Some("codex"));
    }


    #[test]
    fn subprocess_activity_separates_provider_and_nonprovider_processes() {
        let children = ProcessChildrenMap::from([(
            10,
            vec![
                ProcessNode {
                    pid: 11,
                    command: r"C:\Users\me\AppData\Roaming\npm\codex.cmd".into(),
                },
                ProcessNode {
                    pid: 12,
                    command: "node.exe build.js".into(),
                },
            ],
        )]);
        let activity = inspect_subprocess_activity(10, &children);
        assert_eq!(activity.cli_kind, Some("codex"));
        assert!(activity.has_provider_descendant);
        assert!(activity.has_non_provider_subprocess);
        assert!(activity.has_running_subprocess);

        let provider_only = ProcessChildrenMap::from([(
            10,
            vec![ProcessNode {
                pid: 11,
                command: "codex".into(),
            }],
        )]);
        let activity = inspect_subprocess_activity(10, &provider_only);
        assert!(activity.has_provider_descendant);
        assert!(!activity.has_non_provider_subprocess);
    }

    #[test]
    fn runtime_env_and_submitted_input_drive_detected_cli_kind() {
        let thread_id = unique_thread_id("terminal-activity-input");
        let env = vec![
            (SYNARA_TERMINAL_CLI_KIND_ENV_KEY.to_string(), "codex".to_string()),
        ];
        let session = Session::errored(
            &thread_id,
            "default",
            &std::env::temp_dir().to_string_lossy(),
            120,
            30,
            &env,
            false,
            "",
            None,
        );
        assert_eq!(
            *session
                .detected_cli_kind
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            Some("codex")
        );

        consume_session_input_identity(&session, "git push origin main\r");
        assert_eq!(
            *session
                .detected_cli_kind
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            None
        );
        assert!(!session.has_running_subprocess.load(Ordering::Relaxed));

        consume_session_input_identity(&session, "codex --model gpt-5.4\r");
        assert_eq!(
            *session
                .detected_cli_kind
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            Some("codex")
        );
        assert!(session.has_running_subprocess.load(Ordering::Relaxed));
    }

    #[test]
    fn provider_input_output_activity_grace_matches_upstream() {
        let thread_id = unique_thread_id("terminal-provider-grace");
        let session = Session::errored(
            &thread_id,
            "default",
            &std::env::temp_dir().to_string_lossy(),
            120,
            30,
            &[],
            false,
            "",
            None,
        );
        session.last_input_ms.store(1_000, Ordering::Relaxed);
        assert!(is_provider_session_busy(&session, 120_999));
        assert!(!is_provider_session_busy(&session, 121_001));
        session
            .last_output_ms
            .store(100_000, Ordering::Relaxed);
        assert!(is_provider_session_busy(&session, 129_999));
        assert!(!is_provider_session_busy(&session, 130_001));
    }

    #[test]
    fn polled_provider_activity_follows_process_and_output_lifecycle() {
        let thread_id = unique_thread_id("terminal-provider-poll");
        let session = Session::errored(
            &thread_id,
            "default",
            &std::env::temp_dir().to_string_lossy(),
            120,
            30,
            &[],
            false,
            "",
            None,
        );
        consume_session_input_identity(&session, "codex\r");
        let now = now_ms();
        session.last_input_ms.store(now - 31_000, Ordering::Relaxed);
        session.last_output_ms.store(now - 1_000, Ordering::Relaxed);
        let provider_activity = SubprocessActivity {
            cli_kind: Some("codex"),
            has_running_subprocess: true,
            has_provider_descendant: true,
            has_non_provider_subprocess: false,
        };
        let first = evaluate_polled_activity(&session, &provider_activity, now);
        assert_eq!(first, (true, Some("codex"), true));
        update_activity_state(&session, first.0, first.1, first.2);

        let idle_activity = SubprocessActivity::default();
        let later = now + 31_000;
        let second = evaluate_polled_activity(&session, &idle_activity, later);
        assert_eq!(second, (false, None, false));
    }

    #[test]
    fn hook_events_drive_managed_agent_state() {
        let thread_id = unique_thread_id("terminal-hook-state");
        let session = Session::errored(
            &thread_id,
            "default",
            &std::env::temp_dir().to_string_lossy(),
            120,
            30,
            &[],
            false,
            "",
            None,
        );
        consume_hook_events(&session, &["Start".to_string()]);
        assert!(session.managed_agent_observed.load(Ordering::Relaxed));
        assert!(session.managed_agent_running.load(Ordering::Relaxed));
        assert_eq!(
            *session
                .managed_agent_state
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            Some("running")
        );
        assert!(session.has_running_subprocess.load(Ordering::Relaxed));

        consume_hook_events(&session, &["PermissionRequest".to_string()]);
        assert_eq!(
            *session
                .managed_agent_state
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            Some("attention")
        );
        assert!(session.managed_agent_running.load(Ordering::Relaxed));

        *session
            .detected_cli_kind
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some("claude");
        session
            .provider_descendant_observed
            .store(true, Ordering::Relaxed);
        consume_hook_events(&session, &["Stop".to_string()]);
        assert_eq!(
            *session
                .managed_agent_state
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            Some("review")
        );
        assert!(!session.managed_agent_running.load(Ordering::Relaxed));
        assert!(!session.has_running_subprocess.load(Ordering::Relaxed));
        assert_eq!(
            *session
                .detected_cli_kind
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            None
        );
        assert!(!session.provider_descendant_observed.load(Ordering::Relaxed));
    }

    #[test]
    fn hook_output_without_visible_text_still_updates_state() {
        let thread_id = unique_thread_id("terminal-hook-invisible");
        let session = Session::errored(
            &thread_id,
            "default",
            &std::env::temp_dir().to_string_lossy(),
            120,
            30,
            &[],
            false,
            "",
            None,
        );
        let chunk = "\u{1b}]633;SYNARA_AGENT_EVENT=Start\u{7}";
        let sanitized = sanitize_terminal_history_chunk("", chunk);
        assert!(sanitized.visible_text.is_empty());
        assert_eq!(sanitized.hook_events, vec!["Start".to_string()]);
        append_output_history(&session, chunk);
        assert!(session.managed_agent_observed.load(Ordering::Relaxed));
        assert!(session.managed_agent_running.load(Ordering::Relaxed));
    }

    #[test]
    fn managed_hooks_superset_process_heuristics_in_polling() {
        let thread_id = unique_thread_id("terminal-hook-superset");
        let session = Session::errored(
            &thread_id,
            "default",
            &std::env::temp_dir().to_string_lossy(),
            120,
            30,
            &[],
            false,
            "",
            None,
        );
        consume_hook_events(&session, &["Start".to_string()]);
        let empty_tree = SubprocessActivity::default();
        let now = now_ms();
        let (running, _, _) = evaluate_polled_activity(&session, &empty_tree, now);
        assert!(running, "hook-reported agent must stay busy without process evidence");

        consume_hook_events(&session, &["Stop".to_string()]);
        let (running, _, _) = evaluate_polled_activity(&session, &empty_tree, now);
        assert!(!running, "stopped hook agent with no subprocess must be idle");

        let with_nonprovider = SubprocessActivity {
            cli_kind: None,
            has_running_subprocess: true,
            has_provider_descendant: false,
            has_non_provider_subprocess: true,
        };
        let (running, _, _) = evaluate_polled_activity(&session, &with_nonprovider, now);
        assert!(running, "non-provider subprocess must add to hook state");
    }

    #[test]
    fn provider_output_signature_ignores_controls_and_repeat_redraws() {
        assert_eq!(
            normalize_provider_output_signature("\u{1b}[31m  provider   working \u{1b}[0m\n"),
            "provider working"
        );
        assert_eq!(
            normalize_provider_output_signature("\u{1b}]0;title\u{7}visible"),
            "visible"
        );
    }

    #[test]
    fn utf8_stream_decoder_preserves_split_multibyte_characters() {
        let mut decoder = Utf8StreamDecoder::default();
        let euro = "€".as_bytes();
        assert_eq!(decoder.push(&euro[..1]), "");
        assert_eq!(decoder.push(&euro[1..]), "€");
        assert_eq!(decoder.push(&[0xff]), "�");
    }

    #[test]
    fn history_caps_match_upstream_line_byte_and_utf8_boundaries() {
        assert_eq!(cap_history_lines("l1\nl2\nl3\nl4\n", 2), "l3\nl4\n");
        assert_eq!(cap_history_bytes("anything", 0, 65_536), "");

        let emoji = "🙂".repeat(2_000);
        let capped = cap_history_bytes(&emoji, 401, 65_536);
        assert!(capped.len() <= 401);
        assert!(!capped.contains('\u{fffd}'));

        let styled = format!("{}{}", "a".repeat(100), "\u{1b}[31mRED\u{1b}[0m".repeat(50));
        let capped = cap_history_bytes(&styled, 60, 65_536);
        assert!(capped.starts_with('\u{1b}'));

        let frame = format!("\u{1b}[H{}\n", "y".repeat(500));
        let capped = cap_history_by_limits(&frame.repeat(1_000), 10, 64_000);
        assert!(capped.len() <= 64_000);
        assert!(capped.split('\n').filter(|line| !line.is_empty()).count() <= 10);
    }

    fn eager_cap_history(chunks: &[String], max_lines: usize, max_bytes: usize) -> String {
        let mut history = String::new();
        for chunk in chunks {
            history.push_str(chunk);
            history = cap_history_by_limits(&history, max_lines, max_bytes);
        }
        history
    }

    #[test]
    fn terminal_history_buffer_matches_eager_capping_upstream() {
        let line_chunks: Vec<String> = (0..400).map(|index| format!("line-{index}\n")).collect();
        let mut buffer = TerminalHistoryBuffer::new(50, HISTORY_MAX);
        for chunk in &line_chunks {
            buffer.append(chunk);
        }
        assert_eq!(buffer.to_string(), eager_cap_history(&line_chunks, 50, HISTORY_MAX));

        let redraw_chunks: Vec<String> = (0..500)
            .map(|_| format!("\u{1b}[H\u{1b}[2K{}", "x".repeat(200)))
            .collect();
        let mut buffer = TerminalHistoryBuffer::new(5_000, 16_384);
        for chunk in &redraw_chunks {
            buffer.append(chunk);
        }
        let result = buffer.to_string();
        assert_eq!(result, eager_cap_history(&redraw_chunks, 5_000, 16_384));
        assert!(result.len() <= 16_384);

        let mut mixed_chunks = Vec::new();
        for index in 0..300 {
            let width = 10 + (index % 7) * 40;
            mixed_chunks.push(format!(
                "{}{}",
                "=".repeat(width),
                if index % 3 == 0 { "\n" } else { "" }
            ));
        }
        let mut buffer = TerminalHistoryBuffer::new(30, 4_096);
        for chunk in &mixed_chunks {
            buffer.append(chunk);
        }
        assert_eq!(buffer.to_string(), eager_cap_history(&mixed_chunks, 30, 4_096));
    }

    #[test]
    fn terminal_history_buffer_unicode_and_interleaved_reads_match_upstream() {
        let emoji_chunks = vec!["🙂".to_string(); 1_000];
        let mut buffer = TerminalHistoryBuffer::new(5_000, 401);
        for chunk in &emoji_chunks {
            buffer.append(chunk);
        }
        let result = buffer.to_string();
        assert!(!result.contains('\u{fffd}'));
        assert_eq!(result, eager_cap_history(&emoji_chunks, 5_000, 401));

        let chunks: Vec<String> = (0..200)
            .map(|index| format!("row {index} {}\n", "#".repeat(60)))
            .collect();
        let mut interleaved = TerminalHistoryBuffer::new(40, 8_192);
        let mut read_once = TerminalHistoryBuffer::new(40, 8_192);
        for chunk in &chunks {
            interleaved.append(chunk);
            let _ = interleaved.to_string();
            read_once.append(chunk);
        }
        assert_eq!(interleaved.to_string(), read_once.to_string());
        assert_eq!(read_once.to_string(), eager_cap_history(&chunks, 40, 8_192));
    }

    #[test]
    fn history_sanitizer_strips_replay_control_but_keeps_sgr() {
        let sanitized = sanitize_terminal_history_chunk(
            "",
            "a\u{1b}[H\u{1b}[2K\u{1b}[31mred\u{1b}[0m\n",
        );
        assert_eq!(sanitized.visible_text, "a\u{1b}[31mred\u{1b}[0m\n");
        assert_eq!(sanitized.pending_control_sequence, "");
    }

    #[test]
    fn history_sanitizer_carries_split_csi_and_osc_sequences() {
        let first = sanitize_terminal_history_chunk("", "before\u{1b}[3");
        assert_eq!(first.visible_text, "before");
        assert_eq!(first.pending_control_sequence, "\u{1b}[3");
        let second = sanitize_terminal_history_chunk(&first.pending_control_sequence, "1mred");
        assert_eq!(second.visible_text, "\u{1b}[31mred");
        assert_eq!(second.pending_control_sequence, "");

        let first = sanitize_terminal_history_chunk("", "\u{1b}]0;partial");
        assert_eq!(first.visible_text, "");
        let second = sanitize_terminal_history_chunk(&first.pending_control_sequence, " title\u{7}after");
        assert_eq!(second.visible_text, "\u{1b}]0;partial title\u{7}after");
        assert_eq!(second.title_signals, vec!["partial title".to_string()]);
    }

    #[test]
    fn history_sanitizer_strips_color_queries_and_hook_sequences() {
        let hook = format!(
            "\u{1b}]{TERMINAL_HOOK_OSC_PREFIX}Start\u{7}\u{1b}]10;?\u{7}visible"
        );
        let sanitized = sanitize_terminal_history_chunk("", &hook);
        assert_eq!(sanitized.visible_text, "visible");
        assert_eq!(sanitized.hook_events, vec!["Start".to_string()]);
    }

    #[test]
    fn cursor_position_query_is_detected_across_read_boundaries() {
        assert!(contains_cursor_position_query(b"ab[", b"6nrest"));
        assert!(!contains_cursor_position_query(b"ab", b"cd"));
        assert_eq!(query_tail(b"ab[", b"6nrest"), b"est");
    }

    #[test]
    fn descendant_pid_collection_walks_the_whole_tree_once() {
        let children = ProcessChildrenMap::from([
            (
                10,
                vec![
                    ProcessNode { pid: 11, command: "cmd.exe".into() },
                    ProcessNode { pid: 12, command: "python.exe".into() },
                ],
            ),
            (
                11,
                vec![ProcessNode { pid: 13, command: "node.exe".into() }],
            ),
        ]);
        let mut descendants = descendant_pids(10, &children);
        descendants.sort_unstable();
        assert_eq!(descendants, vec![11, 12, 13]);
    }

    fn unique_thread_id(prefix: &str) -> String {
        format!("{prefix}-{}-{}", std::process::id(), now_ms())
    }

    fn open_test_session(thread_id: &str, terminal_id: &str) {
        handle(
            "terminal.open",
            &json!({
                "threadId": thread_id,
                "terminalId": terminal_id,
                "cwd": std::env::temp_dir().to_string_lossy(),
                "cols": 80,
                "rows": 24,
                "streamOutput": false,
            }),
        )
        .expect("open test terminal");
    }

    #[test]
    #[cfg(unix)]
    fn idle_only_write_protects_a_live_foreground_command() {
        let thread_id = unique_thread_id("terminal-busy-write");
        open_test_session(&thread_id, "default");
        let mut payload = json!({"threadId":thread_id,"terminalId":"default","data":"sleep 15\r"});
        handle("terminal.write", &payload).expect("start foreground command");
        let session = find_session(&payload).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        // Login shells can launch short-lived children before reading our input.
        loop {
            let children = capture_process_children_map(&mut System::new());
            if children.get(&session.pid).is_some_and(|processes| {
                processes.iter().any(|child| process_executable_name(&child.command) == "sleep")
            }) {
                break;
            }
            if std::time::Instant::now() >= deadline {
                handle("terminal.close", &json!({"threadId":thread_id})).expect("close shell");
                panic!("foreground sleep did not start");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        // Ensure it is the child process, not the recent keystroke, blocking navigation.
        session.last_input_ms.store(0, Ordering::Relaxed);
        payload["data"] = json!("cd '/'\r");
        payload["onlyIfIdle"] = json!(true);
        let result = handle("terminal.write", &payload);
        handle("terminal.close", &json!({"threadId":thread_id})).expect("close busy shell");
        assert_eq!(result.expect_err("navigation must not reach stdin").1, Some("TERMINAL_BUSY"));
    }

    #[test]
    fn close_without_terminal_id_closes_every_thread_session() {
        let thread_id = unique_thread_id("terminal-close-all");
        open_test_session(&thread_id, "one");
        open_test_session(&thread_id, "two");
        assert!(test_session_probe(&thread_id, "one").is_some());
        assert!(test_session_probe(&thread_id, "two").is_some());

        handle("terminal.close", &json!({"threadId": thread_id})).expect("close thread sessions");
        assert!(test_session_probe(&thread_id, "one").is_none());
        assert!(test_session_probe(&thread_id, "two").is_none());

        // Upstream `closeThreadSessions` resolves when the thread has no sessions.
        handle("terminal.close", &json!({"threadId": thread_id})).expect("close empty thread");
    }

    #[test]
    fn close_with_terminal_id_still_closes_only_that_session() {
        let thread_id = unique_thread_id("terminal-close-one");
        open_test_session(&thread_id, "one");
        open_test_session(&thread_id, "two");

        handle(
            "terminal.close",
            &json!({"threadId": thread_id, "terminalId": "one", "deleteHistory": true}),
        )
        .expect("close one session");
        assert!(test_session_probe(&thread_id, "one").is_none());
        assert!(test_session_probe(&thread_id, "two").is_some());

        handle("terminal.close", &json!({"threadId": thread_id})).expect("close leftovers");
        assert!(test_session_probe(&thread_id, "two").is_none());
    }

    fn wait_for_persisted_test_history(
        thread_id: &str,
        terminal_id: &str,
        marker: &str,
        timeout: Duration,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if test_session_probe(thread_id, terminal_id)
                .and_then(|snapshot| snapshot["history"].as_str().map(str::to_string))
                .is_some_and(|history| history.contains(marker))
            {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        false
    }

    #[test]
    fn terminal_history_write_cache_skips_identical_rewrites() {
        let thread_id = unique_thread_id("terminal-history-cache");
        let key = (thread_id, "default".to_string());
        let path = terminal_history_path(&key.0, &key.1);
        let _ = std::fs::remove_file(&path);
        let mut persisted = HashMap::new();
        write_cached_history(&mut persisted, &key, "same");
        let first = std::fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .expect("first history write");
        std::thread::sleep(Duration::from_millis(100));
        write_cached_history(&mut persisted, &key, "same");
        let second = std::fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .expect("cached history write");
        assert_eq!(first, second, "identical history must not be rewritten");
        write_cached_history(&mut persisted, &key, "changed");
        let third = std::fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .expect("changed history write");
        assert_ne!(second, third, "changed history must be rewritten");

        let thread_id = unique_thread_id("terminal-history-cache-read");
        let path = terminal_history_path(&thread_id, "default");
        let _ = std::fs::remove_file(&path);
        std::fs::create_dir_all(terminal_logs_dir()).expect("create terminal logs dir");
        std::fs::write(&path, "cached").expect("seed cached history");
        let first = std::fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .expect("seeded history metadata");
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            read_persisted_history(&thread_id, "default").expect("read cached history"),
            "cached"
        );
        persist_history_now(&thread_id, "default", "cached".to_string())
            .expect("flush identical history");
        let second = std::fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .expect("deduped history metadata");
        assert_eq!(first, second, "read cache must dedupe an identical flush");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn terminal_history_persists_restores_and_deletes_upstream() {
        let thread_id = unique_thread_id("terminal-history-restore");
        let marker = format!("MARKER-{}", now_ms());
        let path = terminal_history_path(&thread_id, "default");
        let _ = std::fs::remove_file(&path);

        open_test_session(&thread_id, "default");
        let input = if cfg!(target_os = "windows") {
            format!("echo {marker}\r")
        } else {
            format!("echo {marker}\n")
        };
        handle(
            "terminal.write",
            &json!({"threadId": thread_id, "terminalId": "default", "data": input}),
        )
        .expect("write marker");
        assert!(
            wait_for_persisted_test_history(&thread_id, "default", &marker, Duration::from_secs(8)),
            "terminal history did not observe the marker"
        );
        handle(
            "terminal.close",
            &json!({"threadId": thread_id, "terminalId": "default"}),
        )
        .expect("close and persist");
        assert!(path.exists(), "close must persist terminal history");

        let reopened = handle(
            "terminal.open",
            &json!({
                "threadId": thread_id,
                "terminalId": "default",
                "cwd": std::env::temp_dir().to_string_lossy(),
                "streamOutput": false,
            }),
        )
        .expect("reopen terminal")
        .expect("reopen snapshot");
        assert!(
            reopened["history"].as_str().is_some_and(|history| history.contains(&marker)),
            "reopen must restore persisted history"
        );

        handle(
            "terminal.close",
            &json!({"threadId": thread_id, "terminalId": "default", "deleteHistory": true}),
        )
        .expect("delete persisted history");
        assert!(!path.exists(), "deleteHistory must remove the history file");
    }

    #[test]
    fn legacy_terminal_history_migrates_sanitized_and_capped() {
        let thread_id = unique_thread_id("terminal-history/legacy");
        let next_path = terminal_history_path(&thread_id, "default");
        let legacy_path = legacy_terminal_history_path(&thread_id);
        let _ = std::fs::remove_file(&next_path);
        let _ = std::fs::remove_file(&legacy_path);
        std::fs::create_dir_all(terminal_logs_dir()).expect("create terminal logs dir");
        std::fs::write(
            &legacy_path,
            "before\u{1b}[H\u{1b}[2K\u{1b}[31mlegacy\u{1b}[0m\n",
        )
        .expect("write legacy history");

        let restored = read_persisted_history(&thread_id, "default").expect("read migrated history");
        assert_eq!(restored, "before\u{1b}[31mlegacy\u{1b}[0m\n");
        assert!(next_path.exists(), "legacy history must migrate to the scoped path");
        assert!(!legacy_path.exists(), "legacy history file must be removed");
        let _ = std::fs::remove_file(next_path);
    }

    #[test]
    fn terminal_session_keys_do_not_collide_on_colons() {
        let base = unique_thread_id("terminal-key-collision");
        let first_thread = base.clone();
        let first_terminal = "x:y";
        let second_thread = format!("{base}:x");
        let second_terminal = "y";
        with_forced_spawn_failure(|| {
            handle(
                "terminal.open",
                &json!({
                    "threadId": &first_thread,
                    "terminalId": first_terminal,
                    "cwd": std::env::temp_dir().to_string_lossy(),
                    "streamOutput": false,
                }),
            )
        })
        .expect("open first colon-key fixture");
        with_forced_spawn_failure(|| {
            handle(
                "terminal.open",
                &json!({
                    "threadId": &second_thread,
                    "terminalId": second_terminal,
                    "cwd": std::env::temp_dir().to_string_lossy(),
                    "streamOutput": false,
                }),
            )
        })
        .expect("open second colon-key fixture");
        assert!(test_session_probe(&first_thread, first_terminal).is_some());
        assert!(test_session_probe(&second_thread, second_terminal).is_some());
        handle(
            "terminal.close",
            &json!({"threadId": &first_thread, "terminalId": first_terminal, "deleteHistory": true}),
        )
        .expect("close first fixture");
        assert!(test_session_probe(&first_thread, first_terminal).is_none());
        assert!(test_session_probe(&second_thread, second_terminal).is_some());
        handle(
            "terminal.close",
            &json!({"threadId": &second_thread, "terminalId": second_terminal, "deleteHistory": true}),
        )
        .expect("close second fixture");
    }

    #[test]
    fn idle_only_close_requires_an_explicit_terminal_id() {
        let err = handle(
            "terminal.close",
            &json!({"threadId": "terminal-idle-no-id", "onlyIfIdle": true}),
        )
        .expect_err("idle-only close without a terminalId must fail");
        assert_eq!(err.0, "An idle-only close requires a terminalId.");
        assert_eq!(err.1, Some("VALIDATION"));
    }

    fn wait_for_terminal_event(
        rx: &mut broadcast::Receiver<Value>,
        timeout: Duration,
        mut matches: impl FnMut(&Value) -> bool,
    ) -> Option<Value> {
        let deadline = Instant::now() + timeout;
        loop {
            while let Ok(event) = rx.try_recv() {
                if matches(&event) {
                    return Some(event);
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn open_and_restart_validate_cwd_before_registering_a_session() {
        let thread_id = unique_thread_id("terminal-cwd-validation");
        let missing = std::env::temp_dir().join(format!("missing-{thread_id}"));
        let missing_text = missing.to_string_lossy().to_string();
        let err = handle(
            "terminal.open",
            &json!({"threadId": thread_id, "terminalId": "default", "cwd": missing_text}),
        )
        .expect_err("missing cwd must reject terminal.open");
        assert_eq!(err.0, format!("Terminal cwd does not exist: {missing_text}"));
        assert!(test_session_probe(&thread_id, "default").is_none());

        let file_path = std::env::temp_dir().join(format!("file-{thread_id}"));
        std::fs::write(&file_path, b"not a directory").expect("create cwd file fixture");
        let file_text = file_path.to_string_lossy().to_string();
        let err = handle(
            "terminal.restart",
            &json!({
                "threadId": thread_id,
                "terminalId": "default",
                "cwd": file_text,
                "cols": 80,
                "rows": 24,
            }),
        )
        .expect_err("a file cwd must reject terminal.restart");
        assert_eq!(err.0, format!("Terminal cwd is not a directory: {file_text}"));
        assert!(test_session_probe(&thread_id, "default").is_none());
        let _ = std::fs::remove_file(file_path);
    }

    #[test]
    fn restart_and_resize_require_dimensions_before_session_state() {
        let thread_id = unique_thread_id("terminal-required-dimensions");
        let err = handle(
            "terminal.restart",
            &json!({
                "threadId": thread_id,
                "terminalId": "default",
                "cwd": std::env::temp_dir().to_string_lossy(),
                "cols": 80,
            }),
        )
        .expect_err("restart without rows must fail schema validation");
        assert_eq!(err.0, "rows is required");
        assert!(test_session_probe(&thread_id, "default").is_none());

        open_error_snapshot(&thread_id);
        let err = handle(
            "terminal.resize",
            &json!({"threadId": thread_id, "terminalId": "default", "rows": 30}),
        )
        .expect_err("resize without cols must fail schema validation");
        assert_eq!(err.0, "cols is required");
        handle(
            "terminal.close",
            &json!({"threadId": thread_id, "terminalId": "default"}),
        )
        .expect("close errored fixture");
    }

    #[test]
    fn defaulted_open_dimensions_and_exited_write_resize_match_upstream() {
        let thread_id = unique_thread_id("terminal-defaults-exited");
        let snapshot = handle(
            "terminal.open",
            &json!({
                "threadId": thread_id,
                "terminalId": "default",
                "cwd": std::env::temp_dir().to_string_lossy(),
                "streamOutput": false,
            }),
        )
        .expect("open with default dimensions")
        .expect("snapshot");
        assert_eq!(snapshot["status"], "running");
        let probe = test_session_probe(&thread_id, "default").expect("running probe");
        assert_eq!(probe["cols"], DEFAULT_OPEN_COLS);
        assert_eq!(probe["rows"], DEFAULT_OPEN_ROWS);

        let exit_input = if cfg!(target_os = "windows") { "exit\r" } else { "exit\n" };
        handle(
            "terminal.write",
            &json!({"threadId": thread_id, "terminalId": "default", "data": exit_input}),
        )
        .expect("write shell exit");
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if test_session_probe(&thread_id, "default")
                .and_then(|probe| probe["status"].as_str().map(str::to_string))
                .as_deref()
                == Some("exited")
            {
                break;
            }
            assert!(Instant::now() < deadline, "shell did not exit in time");
            std::thread::sleep(Duration::from_millis(50));
        }

        handle(
            "terminal.write",
            &json!({"threadId": thread_id, "terminalId": "default", "data": "echo ignored\r"}),
        )
        .expect("writes to an exited terminal are silent no-ops upstream");
        let err = handle(
            "terminal.resize",
            &json!({"threadId": thread_id, "terminalId": "default", "cols": 100, "rows": 30}),
        )
        .expect_err("resize rejects an exited terminal upstream");
        assert_eq!(err.1, Some("TERMINAL_NOT_RUNNING"));
        handle(
            "terminal.close",
            &json!({"threadId": thread_id, "terminalId": "default"}),
        )
        .expect("close exited terminal");
        assert!(test_session_probe(&thread_id, "default").is_none());
    }

    #[test]
    fn close_with_unknown_terminal_id_is_a_silent_noop() {
        let thread_id = unique_thread_id("terminal-close-unknown");
        open_test_session(&thread_id, "kept");

        let result = handle(
            "terminal.close",
            &json!({"threadId": thread_id, "terminalId": "missing", "deleteHistory": true}),
        )
        .expect("closing an unknown terminal id is a no-op");
        assert!(result.is_none());
        assert!(
            test_session_probe(&thread_id, "kept").is_some(),
            "an explicit unknown terminalId must not fall back to a thread-wide close"
        );

        // Upstream `assertSessionIdle` returns early when the session does not
        // exist, so an idle-only close of an unknown id is also a no-op.
        handle(
            "terminal.close",
            &json!({"threadId": thread_id, "terminalId": "missing", "onlyIfIdle": true}),
        )
        .expect("idle-only close of an unknown terminal id is a no-op");
        assert!(test_session_probe(&thread_id, "kept").is_some());

        // A schema-overlong id stays an explicit per-session lookup rather than
        // widening to the thread's other sessions.
        let long_id = "x".repeat(129);
        handle(
            "terminal.close",
            &json!({"threadId": thread_id, "terminalId": long_id}),
        )
        .expect("malformed explicit terminal id is a no-op");
        assert!(test_session_probe(&thread_id, "kept").is_some());

        handle("terminal.close", &json!({"threadId": thread_id})).expect("close leftover");
        assert!(test_session_probe(&thread_id, "kept").is_none());
    }

    fn drain_terminal_events(rx: &mut broadcast::Receiver<Value>) -> Vec<Value> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    fn process_present(pid: u32) -> bool {
        let mut system = System::new();
        system.refresh_processes();
        system.process(sysinfo::Pid::from_u32(pid)).is_some()
    }

    fn wait_for_process_state(pid: u32, present: bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if process_present(pid) == present {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn open_error_snapshot(thread_id: &str) -> Value {
        with_forced_spawn_failure(|| {
            handle(
                "terminal.open",
                &json!({
                    "threadId": thread_id,
                    "terminalId": "default",
                    "cwd": std::env::temp_dir().to_string_lossy(),
                    "cols": 80,
                    "rows": 24,
                    "streamOutput": false,
                }),
            )
        })
        .expect("a spawn failure still resolves terminal.open with a snapshot")
        .expect("error snapshot")
    }

    #[test]
    fn inactive_terminal_sessions_evict_oldest_after_upstream_retention_limit() {
        let thread_id = unique_thread_id("terminal-eviction");
        for index in 0..=MAX_RETAINED_INACTIVE_SESSIONS {
            let terminal_id = format!("evict-{index}");
            with_forced_spawn_failure(|| {
                handle(
                    "terminal.open",
                    &json!({
                        "threadId": thread_id,
                        "terminalId": terminal_id,
                        "cwd": std::env::temp_dir().to_string_lossy(),
                        "streamOutput": false,
                    }),
                )
            })
            .expect("open errored eviction fixture");
        }
        assert!(test_session_probe(&thread_id, "evict-0").is_none());
        assert!(
            test_session_probe(&thread_id, &format!("evict-{MAX_RETAINED_INACTIVE_SESSIONS}"))
                .is_some()
        );
        handle(
            "terminal.close",
            &json!({"threadId": thread_id, "deleteHistory": true}),
        )
        .expect("close eviction fixtures");
    }

    #[test]
    fn open_spawn_failure_registers_error_state_and_emits_error() {
        let thread_id = unique_thread_id("terminal-open-error");
        let mut rx = subscribe();
        let snapshot = open_error_snapshot(&thread_id);

        assert_eq!(snapshot["threadId"], thread_id);
        assert_eq!(snapshot["terminalId"], "default");
        assert_eq!(snapshot["status"], "error");
        assert!(snapshot["pid"].is_null());
        assert_eq!(snapshot["history"], "");
        assert!(snapshot["exitCode"].is_null());
        assert!(snapshot["exitSignal"].is_null());

        let probe = test_session_probe(&thread_id, "default")
            .expect("upstream keeps a failed initial open registered with error state");
        assert_eq!(probe["status"], "error");
        assert!(probe["pid"].is_null());
        assert_eq!(
            probe["cwd"].as_str(),
            Some(std::env::temp_dir().to_string_lossy().as_ref())
        );
        assert_eq!(probe["streamOutput"], false);

        // Registration lands before the event, and a failed open publishes no
        // started event: the error is the only lifecycle event.
        let events = drain_terminal_events(&mut rx);
        let error = events
            .iter()
            .find(|event| {
                event["type"].as_str() == Some("error")
                    && event["threadId"].as_str() == Some(thread_id.as_str())
            })
            .expect("spawn failure must publish the error event the dev-server reaper observes");
        assert_eq!(error["terminalId"], "default");
        assert!(!error["message"].as_str().unwrap_or("").trim().is_empty());
        assert!(
            error["createdAt"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        );
        assert!(
            !events.iter().any(|event| {
                event["type"].as_str() == Some("started")
                    && event["threadId"].as_str() == Some(thread_id.as_str())
            }),
            "a failed open must not publish a started event"
        );

        handle(
            "terminal.close",
            &json!({"threadId": thread_id, "deleteHistory": true}),
        )
        .expect("close errored session");
        assert!(test_session_probe(&thread_id, "default").is_none());
    }

    #[test]
    fn errored_session_rejects_input_but_allows_clear_and_close() {
        let thread_id = unique_thread_id("terminal-open-error-ops");
        open_error_snapshot(&thread_id);

        let err = handle(
            "terminal.write",
            &json!({"threadId": thread_id, "terminalId": "default", "data": "echo hi\r"}),
        )
        .expect_err("writing to a process-less session fails like upstream");
        assert_eq!(err.1, Some("TERMINAL_NOT_RUNNING"));

        let err = handle(
            "terminal.resize",
            &json!({"threadId": thread_id, "terminalId": "default", "cols": 100, "rows": 30}),
        )
        .expect_err("resizing a process-less session fails like upstream");
        assert_eq!(err.1, Some("TERMINAL_NOT_RUNNING"));

        handle(
            "terminal.clear",
            &json!({"threadId": thread_id, "terminalId": "default"}),
        )
        .expect("clear works on a registered errored session");

        handle(
            "terminal.close",
            &json!({"threadId": thread_id, "terminalId": "default", "onlyIfIdle": true}),
        )
        .expect("an idle-only close of a process-less session proceeds");
        assert!(test_session_probe(&thread_id, "default").is_none());

        handle(
            "terminal.close",
            &json!({"threadId": thread_id, "terminalId": "default"}),
        )
        .expect("closing it again is a silent no-op");
    }

    #[test]
    fn provider_auth_session_reconnects_without_relogin_and_rejects_restart() {
        let thread_id = unique_thread_id("terminal-auth-reconnect");
        let session = register_start_failure(
            &thread_id,
            "default",
            std::env::temp_dir().to_string_lossy().as_ref(),
            80,
            24,
            &[],
            true,
            "",
            &WsErr("spawn failed".to_string(), Some("TERMINAL_FAILED")),
            Some("claude:default"),
        );
        drop(session);

        // Reconnecting with the same account returns the finished login
        // snapshot instead of starting another login, even after it errored.
        let snapshot = handle(
            "terminal.open",
            &json!({
                "threadId": thread_id,
                "terminalId": "default",
                "cwd": std::env::temp_dir().to_string_lossy(),
                "providerAuthInstanceId": "claude:default",
            }),
        )
        .expect("auth reconnect resolves")
        .expect("snapshot");
        assert_eq!(snapshot["status"], "error");

        // A different account, or no account, cannot reuse the terminal.
        for extra in [
            json!({"providerAuthInstanceId": "codex:default"}),
            json!({}),
        ] {
            let mut request = json!({
                "threadId": thread_id,
                "terminalId": "default",
                "cwd": std::env::temp_dir().to_string_lossy(),
            });
            request
                .as_object_mut()
                .expect("request object")
                .extend(extra.as_object().expect("extra object").clone());
            let err = handle("terminal.open", &request).expect_err("mismatched account rejected");
            assert!(err.0.contains("cannot switch"), "{}", err.0);
        }

        let err = handle(
            "terminal.restart",
            &json!({
                "threadId": thread_id,
                "terminalId": "default",
                "cwd": std::env::temp_dir().to_string_lossy(),
                "cols": 80,
                "rows": 24,
            }),
        )
        .expect_err("auth terminals cannot restart");
        assert!(err.0.contains("start a new sign-in attempt"), "{}", err.0);

        handle(
            "terminal.close",
            &json!({"threadId": thread_id, "terminalId": "default"}),
        )
        .expect("close auth session");
    }

    #[test]
    fn provider_auth_open_with_unknown_instance_fails_upstream() {
        let thread_id = unique_thread_id("terminal-auth-unknown");
        let err = handle(
            "terminal.open",
            &json!({
                "threadId": thread_id,
                "terminalId": "default",
                "cwd": std::env::temp_dir().to_string_lossy(),
                "providerAuthInstanceId": "no-such-instance",
            }),
        )
        .expect_err("unknown provider account rejected");
        assert!(err.0.contains("missing or disabled"), "{}", err.0);
    }

    #[test]
    fn open_retry_after_spawn_failure_starts_the_session() {
        let thread_id = unique_thread_id("terminal-open-error-retry");
        assert_eq!(open_error_snapshot(&thread_id)["status"], "error");

        let mut rx = subscribe();
        let retried = handle(
            "terminal.open",
            &json!({
                "threadId": thread_id,
                "terminalId": "default",
                "cwd": std::env::temp_dir().to_string_lossy(),
                "cols": 80,
                "rows": 24,
                "streamOutput": false,
            }),
        )
        .expect("retrying a registered errored session opens")
        .expect("snapshot");
        assert_eq!(retried["status"], "running");
        assert!(retried["pid"].as_u64().is_some_and(|pid| pid > 0));

        let event = wait_for_terminal_event(&mut rx, Duration::from_secs(2), |event| {
            event["type"].as_str() == Some("started")
                && event["threadId"].as_str() == Some(thread_id.as_str())
        })
        .expect("a successful retry publishes the started event");
        assert_eq!(event["snapshot"]["status"], "running");

        // The retry preserved the errored session's headless mode.
        let probe = test_session_probe(&thread_id, "default").expect("running session");
        assert_eq!(probe["status"], "running");
        assert_eq!(probe["streamOutput"], false);

        handle(
            "terminal.close",
            &json!({"threadId": thread_id, "deleteHistory": true}),
        )
        .expect("close retried session");
        assert!(test_session_probe(&thread_id, "default").is_none());
    }

    #[test]
    fn restart_retries_an_errored_session() {
        let thread_id = unique_thread_id("terminal-restart-error-retry");
        open_error_snapshot(&thread_id);

        let mut rx = subscribe();
        let restarted = handle(
            "terminal.restart",
            &json!({
                "threadId": thread_id,
                "terminalId": "default",
                "cwd": std::env::temp_dir().to_string_lossy(),
                "cols": 80,
                "rows": 24,
            }),
        )
        .expect("restarting an errored session opens")
        .expect("snapshot");
        assert_eq!(restarted["status"], "running");
        assert!(restarted["pid"].as_u64().is_some_and(|pid| pid > 0));

        let event = wait_for_terminal_event(&mut rx, Duration::from_secs(2), |event| {
            event["type"].as_str() == Some("restarted")
                && event["threadId"].as_str() == Some(thread_id.as_str())
        })
        .expect("restart publishes a restarted event");
        assert_eq!(event["snapshot"]["status"], "running");

        handle(
            "terminal.close",
            &json!({"threadId": thread_id, "deleteHistory": true}),
        )
        .expect("close restarted session");
        assert!(test_session_probe(&thread_id, "default").is_none());
    }

    #[test]
    fn restart_creates_a_missing_session_with_a_restarted_event() {
        let thread_id = unique_thread_id("terminal-restart-missing");
        let mut rx = subscribe();

        let snapshot = handle(
            "terminal.restart",
            &json!({
                "threadId": thread_id,
                "terminalId": "default",
                "cwd": std::env::temp_dir().to_string_lossy(),
                "cols": 80,
                "rows": 24,
            }),
        )
        .expect("upstream restart creates a missing session instead of rejecting it")
        .expect("snapshot");
        assert_eq!(snapshot["status"], "running");
        assert!(snapshot["pid"].as_u64().is_some_and(|pid| pid > 0));

        let probe = test_session_probe(&thread_id, "default")
            .expect("restart registers the session it created");
        assert_eq!(probe["status"], "running");
        assert_eq!(probe["streamOutput"], true);

        let events = drain_terminal_events(&mut rx);
        let restarted = events
            .iter()
            .find(|event| {
                event["type"].as_str() == Some("restarted")
                    && event["threadId"].as_str() == Some(thread_id.as_str())
            })
            .expect("a created-on-restart session publishes restarted");
        assert_eq!(restarted["snapshot"]["status"], "running");
        assert!(
            !events.iter().any(|event| {
                event["type"].as_str() == Some("started")
                    && event["threadId"].as_str() == Some(thread_id.as_str())
            }),
            "restart must publish restarted, never started"
        );

        handle(
            "terminal.close",
            &json!({"threadId": thread_id, "deleteHistory": true}),
        )
        .expect("close created session");
        assert!(test_session_probe(&thread_id, "default").is_none());
    }

    #[test]
    fn restart_missing_session_spawn_failure_registers_error_state() {
        let thread_id = unique_thread_id("terminal-restart-missing-error");
        let mut rx = subscribe();

        let snapshot = with_forced_spawn_failure(|| {
            handle(
                "terminal.restart",
                &json!({
                    "threadId": thread_id,
                    "terminalId": "default",
                    "cwd": std::env::temp_dir().to_string_lossy(),
                    "cols": 80,
                    "rows": 24,
                    "env": {"MARKER": "restart-value"},
                }),
            )
        })
        .expect("a failed restart still resolves with the error snapshot")
        .expect("snapshot");
        assert_eq!(snapshot["status"], "error");
        assert!(snapshot["pid"].is_null());
        assert_eq!(
            snapshot["cwd"].as_str(),
            Some(std::env::temp_dir().to_string_lossy().as_ref())
        );

        let probe = test_session_probe(&thread_id, "default")
            .expect("a failed restart of a missing session registers error state");
        assert_eq!(probe["status"], "error");
        assert!(probe["pid"].is_null());
        assert_eq!(
            test_session_env_probe(&thread_id, "default"),
            Some(vec![("MARKER".to_string(), "restart-value".to_string())])
        );

        let events = drain_terminal_events(&mut rx);
        assert!(events.iter().any(|event| {
            event["type"].as_str() == Some("error")
                && event["threadId"].as_str() == Some(thread_id.as_str())
                && event["terminalId"].as_str() == Some("default")
        }));
        assert!(
            !events.iter().any(|event| {
                event["type"].as_str() == Some("restarted")
                    && event["threadId"].as_str() == Some(thread_id.as_str())
            }),
            "a failed restart must not publish a restarted event"
        );

        handle(
            "terminal.close",
            &json!({"threadId": thread_id, "deleteHistory": true}),
        )
        .expect("close errored restart session");
        assert!(test_session_probe(&thread_id, "default").is_none());
    }

    #[test]
    fn failed_restart_terminates_the_previous_pty_child() {
        let thread_id = unique_thread_id("terminal-restart-no-leak");
        let snapshot = handle(
            "terminal.open",
            &json!({
                "threadId": thread_id,
                "terminalId": "default",
                "cwd": std::env::temp_dir().to_string_lossy(),
                "cols": 80,
                "rows": 24,
                "streamOutput": false,
            }),
        )
        .expect("open live session")
        .expect("snapshot");
        let pid = snapshot["pid"].as_u64().expect("live pid") as u32;
        assert!(
            wait_for_process_state(pid, true, Duration::from_secs(5)),
            "the opened shell must be running"
        );

        let failed = with_forced_spawn_failure(|| {
            handle(
                "terminal.restart",
                &json!({
                    "threadId": thread_id,
                    "terminalId": "default",
                    "cwd": std::env::temp_dir().to_string_lossy(),
                    "cols": 80,
                    "rows": 24,
                }),
            )
        })
        .expect("failed restart resolves with the error snapshot")
        .expect("snapshot");
        assert_eq!(failed["status"], "error");

        assert!(
            wait_for_process_state(pid, false, Duration::from_secs(10)),
            "restart must not leak the previous PTY child process"
        );

        handle(
            "terminal.close",
            &json!({"threadId": thread_id, "deleteHistory": true}),
        )
        .expect("close errored session");
        assert!(test_session_probe(&thread_id, "default").is_none());
    }

    #[test]
    fn archive_fence_closes_only_sessions_opened_at_or_before_the_cutoff() {
        let cutoff = crate::orchestration_engine::iso_ms("2026-01-01T00:00:00.000Z").unwrap();
        assert!(opened_at_or_before("2026-01-01T00:00:00.000Z", cutoff));
        assert!(opened_at_or_before("2025-12-31T23:59:59.999Z", cutoff));
        assert!(!opened_at_or_before("2026-01-01T00:00:00.001Z", cutoff));
        let invalid = close_thread_sessions_opened_at_or_before("thread", "not-a-timestamp")
            .unwrap_err();
        assert_eq!(
            invalid.0,
            "Invalid terminal archive fence timestamp: not-a-timestamp"
        );
    }

    #[test]
    fn startup_input_waits_for_cursor_handshake_and_flushes_after_response() {
        let gate = Mutex::new(StartupInputGate {
            awaiting_cursor_handshake: true,
            pending: Vec::new(),
        });
        let mut writer = Vec::new();

        gated_input_write(&mut writer, &gate, b"Write-Output hi\r").expect("queue early input");
        assert!(
            writer.is_empty(),
            "early input must wait for the PowerShell cursor-position handshake"
        );
        assert_eq!(
            gate.lock().unwrap().pending,
            b"Write-Output hi\r".to_vec()
        );

        complete_cursor_handshake_write(&mut writer, &gate, b"\x1b[1;1R")
            .expect("flush handshake response");
        assert_eq!(writer, b"\x1b[1;1RWrite-Output hi\r");

        gated_input_write(&mut writer, &gate, b"later").expect("write later input");
        assert_eq!(writer, b"\x1b[1;1RWrite-Output hi\rlater");
    }

    #[test]
    fn cursor_handshake_gate_is_windows_powershell_only() {
        assert!(shell_requires_cursor_handshake("powershell.exe", true));
        assert!(shell_requires_cursor_handshake(
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
            true
        ));
        assert!(shell_requires_cursor_handshake("PWSH.EXE", true));
        assert!(shell_requires_cursor_handshake("\"powershell.exe\"", true));
        assert!(!shell_requires_cursor_handshake("cmd.exe", true));
        assert!(!shell_requires_cursor_handshake("bash", true));
        assert!(!shell_requires_cursor_handshake("powershell.exe", false));
    }

    fn env_value<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter()
            .find(|(candidate, _)| candidate == key)
            .map(|(_, value)| value.as_str())
    }

    #[test]
    fn terminal_spawn_env_filters_reserved_base_keys_and_pins_identity() {
        let mut base_env: Vec<(String, String)> = TERMINAL_ENV_BLOCKLIST
            .iter()
            .map(|key| (key.to_string(), "host-value".to_string()))
            .collect();
        base_env.push(("port".to_string(), "5173".to_string()));
        base_env.push(("synara_auth_token".to_string(), "secret-token".to_string()));
        base_env.push(("vite_dev_server_url".to_string(), "http://localhost".to_string()));
        base_env.push(("KEEP_ME".to_string(), "keep-me".to_string()));

        let env = terminal_spawn_env(&base_env, &[], "terminal-7", true);
        for key in TERMINAL_ENV_BLOCKLIST {
            if *key == "TERM" || *key == "COLORTERM" {
                continue;
            }
            assert!(
                !env.iter()
                    .any(|(candidate, _)| candidate.eq_ignore_ascii_case(key)),
                "{key} must not leak from the base environment"
            );
        }
        assert!(env.iter().all(|(_, value)| value != "host-value"));
        assert_eq!(env_value(&env, "KEEP_ME"), Some("keep-me"));
        assert_eq!(env_value(&env, "TERM"), Some("xterm-color"));
        assert_eq!(env_value(&env, "COLORTERM"), Some("truecolor"));
        assert_eq!(env_value(&env, "SYNARA_TERMINAL_ID"), Some("terminal-7"));
        assert!(env.iter().all(|(_, value)| value != "secret-token"));

        let unix_env = terminal_spawn_env(&base_env, &[], "terminal-7", false);
        assert_eq!(env_value(&unix_env, "TERM"), Some("xterm-256color"));
        assert_eq!(env_value(&unix_env, "COLORTERM"), Some("truecolor"));
        assert_eq!(env_value(&unix_env, "SYNARA_TERMINAL_ID"), Some("terminal-7"));
    }

    #[test]
    fn terminal_spawn_env_applies_runtime_overlay_last_with_windows_case_folding() {
        let base_env = vec![
            ("Path".to_string(), "base-path".to_string()),
            ("TERM".to_string(), "xterm-ghostty".to_string()),
            ("SYNARA_AUTH_TOKEN".to_string(), "secret".to_string()),
            ("KEEP".to_string(), "base".to_string()),
        ];
        let runtime_env = vec![
            ("PATH".to_string(), "runtime-path".to_string()),
            ("term".to_string(), "dumb".to_string()),
            ("COLORTERM".to_string(), "24bit".to_string()),
            ("SYNARA_TERMINAL_ID".to_string(), "custom".to_string()),
            ("SYNARA_PROJECT_ROOT".to_string(), "/repo".to_string()),
            ("VITE_MODE".to_string(), "dev".to_string()),
        ];

        let env = terminal_spawn_env(&base_env, &runtime_env, "terminal-1", true);
        let case_matches = |key: &str| {
            env.iter()
                .filter(|(candidate, _)| candidate.eq_ignore_ascii_case(key))
                .count()
        };
        assert_eq!(case_matches("PATH"), 1);
        assert_eq!(case_matches("TERM"), 1);
        assert_eq!(case_matches("COLORTERM"), 1);
        assert_eq!(case_matches("SYNARA_TERMINAL_ID"), 1);
        let case_value = |key: &str| {
            env.iter()
                .find(|(candidate, _)| candidate.eq_ignore_ascii_case(key))
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(case_value("PATH"), Some("runtime-path"));
        assert_eq!(case_value("TERM"), Some("dumb"));
        assert_eq!(case_value("COLORTERM"), Some("24bit"));
        assert_eq!(case_value("SYNARA_TERMINAL_ID"), Some("custom"));
        assert_eq!(case_value("SYNARA_PROJECT_ROOT"), Some("/repo"));
        assert_eq!(case_value("VITE_MODE"), Some("dev"));
        assert_eq!(case_value("KEEP"), Some("base"));
        assert!(env.iter().all(|(_, value)| value != "secret"));

        let unix_env = terminal_spawn_env(
            &[("TERM".to_string(), "xterm-ghostty".to_string())],
            &[("term".to_string(), "dumb".to_string())],
            "terminal-1",
            false,
        );
        assert_eq!(env_value(&unix_env, "TERM"), Some("xterm-256color"));
        assert_eq!(env_value(&unix_env, "term"), Some("dumb"));
    }

    #[test]
    fn restart_replaces_and_clears_runtime_env_and_snapshots_never_leak_it() {
        let thread_id = unique_thread_id("terminal-env-restart");
        let mut rx = subscribe();
        let snapshot = handle(
            "terminal.open",
            &json!({
                "threadId": thread_id,
                "terminalId": "default",
                "cwd": std::env::temp_dir().to_string_lossy(),
                "cols": 80,
                "rows": 24,
                "streamOutput": false,
                "env": {
                    "B": "two",
                    "A": "one",
                    "SYNARA_DEV_SECRET": "super-secret-env-value",
                },
            }),
        )
        .expect("open with runtime env")
        .expect("snapshot");
        assert_eq!(
            test_session_env_probe(&thread_id, "default"),
            Some(vec![
                ("A".to_string(), "one".to_string()),
                ("B".to_string(), "two".to_string()),
                ("SYNARA_DEV_SECRET".to_string(), "super-secret-env-value".to_string()),
            ])
        );
        assert!(snapshot.get("env").is_none());
        assert!(!snapshot.to_string().contains("super-secret-env-value"));
        let started = wait_for_terminal_event(&mut rx, Duration::from_secs(2), |event| {
            event["type"].as_str() == Some("started")
                && event["threadId"].as_str() == Some(thread_id.as_str())
        })
        .expect("started event");
        assert!(started["snapshot"].get("env").is_none());
        assert!(!started.to_string().contains("super-secret-env-value"));

        handle(
            "terminal.open",
            &json!({
                "threadId": thread_id,
                "terminalId": "default",
                "cwd": std::env::temp_dir().to_string_lossy(),
                "cols": 80,
                "rows": 24,
                "streamOutput": false,
                "env": {"A": "changed"},
            }),
        )
        .expect("re-open running session");
        assert!(
            test_session_env_probe(&thread_id, "default")
                .expect("runtime env probe")
                .iter()
                .any(|(key, value)| key == "A" && value == "one"),
            "reattaching a running terminal must preserve its original runtime env"
        );

        let error = with_forced_spawn_failure(|| {
            handle(
                "terminal.restart",
                &json!({
                    "threadId": thread_id,
                    "terminalId": "default",
                    "cwd": std::env::temp_dir().to_string_lossy(),
                    "cols": 80,
                    "rows": 24,
                    "env": {"MARKER": "restart-value"},
                }),
            )
        })
        .expect("forced restart failure resolves with the error snapshot")
        .expect("snapshot");
        assert_eq!(error["status"], "error");
        assert!(error["pid"].is_null());
        assert_eq!(
            test_session_env_probe(&thread_id, "default"),
            Some(vec![("MARKER".to_string(), "restart-value".to_string())]),
            "restart replaces the stored runtime env instead of merging or preserving"
        );

        let error = with_forced_spawn_failure(|| {
            handle(
                "terminal.restart",
                &json!({
                    "threadId": thread_id,
                    "terminalId": "default",
                    "cwd": std::env::temp_dir().to_string_lossy(),
                    "cols": 80,
                    "rows": 24,
                }),
            )
        })
        .expect("forced restart failure without env resolves with the error snapshot")
        .expect("snapshot");
        assert_eq!(error["status"], "error");
        assert!(error["pid"].is_null());
        assert_eq!(
            test_session_env_probe(&thread_id, "default"),
            Some(Vec::new()),
            "restart without env clears the previous runtime env"
        );

        handle(
            "terminal.close",
            &json!({"threadId": thread_id, "deleteHistory": true}),
        )
        .expect("close env session");
        assert!(test_session_probe(&thread_id, "default").is_none());
    }

    #[test]
    fn terminal_runtime_env_normalizes_and_treats_empty_as_absent() {
        assert_eq!(
            terminal_runtime_env(&json!({"env": {"B": "2", "A": "1"}})),
            vec![("A".to_string(), "1".to_string()), ("B".to_string(), "2".to_string())]
        );
        assert!(terminal_runtime_env(&json!({})).is_empty());
        assert!(terminal_runtime_env(&json!({"env": {}})).is_empty());
        assert!(
            terminal_spawn_env(
                &[("KEEP".to_string(), "base".to_string())],
                &terminal_runtime_env(&json!({"env": {}})),
                "t",
                true
            )
            .iter()
            .all(|(key, _)| key != "MARKER")
        );
    }

    #[cfg(windows)]
    #[test]
    fn immediate_write_after_open_executes_in_windows_powershell() {
        let thread_id = unique_thread_id("terminal-startup-write");
        handle(
            "terminal.open",
            &json!({
                "threadId": thread_id,
                "terminalId": "default",
                "cwd": std::env::temp_dir().to_string_lossy(),
                "cols": 80,
                "rows": 24,
                "streamOutput": false,
            }),
        )
        .expect("open terminal");
        handle(
            "terminal.write",
            &json!({
                "threadId": thread_id,
                "terminalId": "default",
                "data": "Write-Output ('terminal-startup-' + (40 + 2))\r",
            }),
        )
        .expect("write immediately after open");

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut history = String::new();
        while Instant::now() < deadline {
            if let Some(probe) = test_session_probe(&thread_id, "default") {
                history = probe["history"].as_str().unwrap_or("").to_string();
                if history.contains("terminal-startup-42") {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        handle(
            "terminal.close",
            &json!({"threadId": thread_id, "deleteHistory": true}),
        )
        .expect("close startup session");
        assert!(
            history.contains("terminal-startup-42"),
            "immediate input was lost during PowerShell startup: {history:?}"
        );
    }
}
