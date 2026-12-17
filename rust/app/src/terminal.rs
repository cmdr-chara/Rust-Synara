//! `terminal.*` — native PTY sessions owned by this server.
//!
//! Sessions live keyed by `threadId:terminalId`. Each spawns the user's
//! login shell in a pty (portable-pty), drains output into a bounded history
//! and broadcasts the `TerminalEvent` union on a global channel that
//! `terminal.subscribeEvents` replays to subscribers.

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use sysinfo::System;
use tokio::sync::broadcast;

use crate::todo::WsErr;

const DEFAULT_TERMINAL_ID: &str = "default";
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
const OUTPUT_BATCH_MAX_BYTES: usize = 262_144;
const OUTPUT_BATCH_MAX_LATENCY: Duration = Duration::from_millis(50);

/// Lifecycle cleanup: close every terminal session a thread owns. Deletion
/// never leaves the shell processes behind; history cleanup follows the same
/// path as an explicit `terminal.close` without the idle guard.
pub(crate) fn close_thread_sessions(thread_id: &str) {
    close_thread_sessions_for_thread(thread_id, false);
}

/// Retire a session and release its PTY tree. Mirrors an explicit
/// `terminal.close` so a batcher/reader never keeps emitting after removal.
fn retire_session(session: &Session, delete_history: bool) {
    session.retired.store(true, Ordering::Relaxed);
    session.output_ack_paused.store(false, Ordering::Relaxed);
    session.output_ack_sync.1.notify_all();
    session.output_batch.1.notify_all();
    terminate_process_tree(session);
    if delete_history {
        session
            .history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

/// Upstream `closeThreadSessions`: close every session for the thread. The
/// explicit-id form stays a single-session operation; this one is the
/// no-`terminalId` shape and has no idle guard (the caller validates that).
fn close_thread_sessions_for_thread(thread_id: &str, delete_history: bool) {
    let prefix = format!("{thread_id}:");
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
    let prefix = format!("{thread_id}:");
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
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Compact ISO-8601 UTC; sub-second precision is not part of the contract.
    let days = secs / 86_400;
    let secs = secs % 86_400;
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    // civil-from-days (Howard Hinnant).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = if mo <= 2 { y + 1 } else { y };
    format!("{yr:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

pub struct Session {
    thread_id: String,
    terminal_id: String,
    cwd: Mutex<String>,
    env: Mutex<Vec<(String, String)>>,
    cols: Mutex<u16>,
    rows: Mutex<u16>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Mutex<Box<dyn Write + Send>>,
    child: Mutex<Box<dyn portable_pty::Child + Send>>,
    pid: u32,
    history: Mutex<String>,
    status: Mutex<&'static str>,
    exit: Mutex<(Option<i64>, Option<i64>)>,
    stream_output: AtomicBool,
    retired: AtomicBool,
    output_unacked_bytes: AtomicU64,
    output_ack_paused: AtomicBool,
    output_ack_sync: (Mutex<()>, Condvar),
    output_batch: (Mutex<OutputBatch>, Condvar),
    output_seq: AtomicU64,
    output_reader_closed: AtomicBool,
    output_batcher_done: AtomicBool,
    terminal_mirror: Mutex<vt100::Parser>,
    has_running_subprocess: AtomicBool,
    last_input_ms: AtomicU64,
    updated_at: Mutex<String>,
    last_opened_at: Mutex<String>,
}

impl Session {
    fn key(&self) -> String {
        format!("{}:{}", self.thread_id, self.terminal_id)
    }

    fn snapshot(&self) -> Value {
        // Output processing is serialized by this lock. Holding it here makes
        // `history` and `outputSeq` one consistent restore point for renderer
        // reattach/reconnect reconciliation.
        let _output_guard = self.output_batch.0.lock().unwrap_or_else(|e| e.into_inner());
        let status = *self.status.lock().unwrap_or_else(|e| e.into_inner());
        let (code, signal) = *self.exit.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "threadId": self.thread_id,
            "terminalId": self.terminal_id,
            "cwd": self.cwd.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            "status": status,
            "pid": if status == "exited" { Value::Null } else { json!(self.pid) },
            "history": self.history.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            "outputSeq": self.output_seq.load(Ordering::Relaxed),
            "exitCode": code.map(Value::from).unwrap_or(Value::Null),
            "exitSignal": signal.map(Value::from).unwrap_or(Value::Null),
            "updatedAt": self.updated_at.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        })
    }

    fn emit(&self, mut event: Value) {
        if self.retired.load(Ordering::Relaxed) {
            return;
        }
        *self.updated_at.lock().unwrap_or_else(|e| e.into_inner()) = now_iso();
        let obj = event.as_object_mut().unwrap();
        obj.insert("threadId".into(), json!(self.thread_id));
        obj.insert("terminalId".into(), json!(self.terminal_id));
        obj.insert("createdAt".into(), json!(now_iso()));
        emit(event);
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

fn emit(event: Value) {
    let _ = STORE.events.send(event);
}

pub fn subscribe() -> broadcast::Receiver<Value> {
    STORE.events.subscribe()
}

#[cfg(test)]
pub(crate) fn test_session_probe(thread_id: &str, terminal_id: &str) -> Option<Value> {
    let key = format!("{thread_id}:{terminal_id}");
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
    let key = format!("{thread_id}:{terminal_id}");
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

#[derive(Default, Clone, Debug, PartialEq, Eq)]
struct SubprocessActivity {
    cli_kind: Option<&'static str>,
    has_running_subprocess: bool,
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
        let _ = session
            .child
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .kill();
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
            let _ = session
                .child
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .kill();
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

fn emit_activity_if_changed(session: &Arc<Session>, activity: &SubprocessActivity) {
    let running = activity.has_running_subprocess;
    if session
        .has_running_subprocess
        .swap(running, Ordering::Relaxed)
        == running
    {
        return;
    }
    session.emit(json!({
        "type": "activity",
        "hasRunningSubprocess": running,
        "cliKind": activity.cli_kind.map(Value::from).unwrap_or(Value::Null),
        "agentState": Value::Null,
    }));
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
                let mut activity = inspect_subprocess_activity(session.pid, &children);
                activity.has_running_subprocess = activity.has_running_subprocess
                    || session_recent_input_active(&session, inspection_started);
                any_busy |= activity.has_running_subprocess;
                emit_activity_if_changed(&session, &activity);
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

fn append_output_history(session: &Session, data: &str) {
    let mut history = session.history.lock().unwrap_or_else(|e| e.into_inner());
    history.push_str(data);
    if history.len() > HISTORY_MAX {
        let cut = history.len() - HISTORY_MAX;
        let cut = history.ceil_char_boundary(cut);
        history.drain(..cut);
    }
}

fn process_output_batch(session: &Session, batch: &mut OutputBatch, emit_events: bool) {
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
}

fn queue_output_bytes(session: &Session, bytes: &[u8]) {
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

fn spawn(
    thread_id: &str,
    terminal_id: &str,
    cwd: &str,
    cols: u16,
    rows: u16,
    env: &[(String, String)],
    stream_output: bool,
) -> Result<Arc<Session>, WsErr> {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| WsErr(format!("openpty failed: {e}"), Some("TERMINAL_OPEN_FAILED")))?;
    let mut errors = Vec::new();
    let mut child = None;
    for candidate in shell_candidates() {
        let mut cmd = CommandBuilder::new(&candidate.shell);
        for arg in &candidate.args {
            cmd.arg(arg);
        }
        cmd.cwd(cwd);
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.env("TERM", if cfg!(target_os = "windows") { "xterm-color" } else { "xterm-256color" });
        cmd.env("SYNARA_TERMINAL_ID", terminal_id);
        match pair.slave.spawn_command(cmd) {
            Ok(spawned) => {
                child = Some(spawned);
                break;
            }
            Err(error) => errors.push(format!("{}: {error}", candidate.shell)),
        }
    }
    let child = child.ok_or_else(|| {
        WsErr(
            format!("spawn failed: {}", errors.join("; ")),
            Some("TERMINAL_OPEN_FAILED"),
        )
    })?;
    let pid = child.process_id().unwrap_or(0);
    let mut reader = pair.master.try_clone_reader().map_err(|e| {
        WsErr(
            format!("pty reader failed: {e}"),
            Some("TERMINAL_OPEN_FAILED"),
        )
    })?;
    let writer = pair.master.take_writer().map_err(|e| {
        WsErr(
            format!("pty writer failed: {e}"),
            Some("TERMINAL_OPEN_FAILED"),
        )
    })?;
    let session = Arc::new(Session {
        thread_id: thread_id.to_string(),
        terminal_id: terminal_id.to_string(),
        cwd: Mutex::new(cwd.to_string()),
        env: Mutex::new(env.to_vec()),
        cols: Mutex::new(cols),
        rows: Mutex::new(rows),
        master: Mutex::new(pair.master),
        writer: Mutex::new(writer),
        child: Mutex::new(child),
        pid,
        history: Mutex::new(String::new()),
        status: Mutex::new("running"),
        exit: Mutex::new((None, None)),
        stream_output: AtomicBool::new(stream_output),
        retired: AtomicBool::new(false),
        output_unacked_bytes: AtomicU64::new(0),
        output_ack_paused: AtomicBool::new(false),
        output_ack_sync: (Mutex::new(()), Condvar::new()),
        output_batch: (Mutex::new(OutputBatch::default()), Condvar::new()),
        output_seq: AtomicU64::new(0),
        output_reader_closed: AtomicBool::new(false),
        output_batcher_done: AtomicBool::new(false),
        terminal_mirror: Mutex::new(vt100::Parser::new(
            std::num::NonZeroU16::new(rows).unwrap_or(std::num::NonZeroU16::MIN),
            std::num::NonZeroU16::new(cols).unwrap_or(std::num::NonZeroU16::MIN),
            5_000,
        )),
        has_running_subprocess: AtomicBool::new(false),
        last_input_ms: AtomicU64::new(0),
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
                            let response = format!("\x1b[{};{}R", row + 1, col + 1);
                            let _ = writer.write_all(response.as_bytes());
                            let _ = writer.flush();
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
                match child.try_wait() {
                    Ok(Some(status)) => break Some(status.exit_code() as i64),
                    _ => {}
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
        *watch.exit.lock().unwrap_or_else(|e| e.into_inner()) = (code, None);
        *watch.status.lock().unwrap_or_else(|e| e.into_inner()) = "exited";
        watch.emit(json!({"type": "exited", "exitCode": code.map(Value::from).unwrap_or(Value::Null), "exitSignal": Value::Null}));
    });
    // Retire any session already occupying this key before replacing it.
    // Drop the map guard before touching the old session's locks.
    let old = {
        STORE
            .sessions
            .lock()
            .unwrap()
            .insert(session.key(), Arc::clone(&session))
    };
    if let Some(old) = old {
        old.retired.store(true, Ordering::Relaxed);
        terminate_process_tree(&old);
    }
    ensure_activity_polling();
    Ok(session)
}

fn terminal_error() -> WsErr {
    WsErr(
        "terminal operation failed".to_string(),
        Some("TERMINAL_FAILED"),
    )
}

pub fn handle(tag: &str, payload: &Value) -> Result<Option<Value>, WsErr> {
    match tag {
        "terminal.open" => {
            let (thread_id, terminal_id) = session_key(payload)?;
            let cwd = string_field(payload, "cwd")?.to_string();
            let cols = dim(payload, "cols", MIN_COLS, MAX_COLS, 80)?;
            let rows = dim(payload, "rows", MIN_ROWS, MAX_ROWS, 24)?;
            let env = env_pairs(payload);
            let stream = payload
                .get("streamOutput")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let key = format!("{thread_id}:{terminal_id}");
            let existing = STORE
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key)
                .cloned();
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
                        existing
                            .master
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .resize(PtySize {
                                rows: target_rows,
                                cols: target_cols,
                                pixel_width: 0,
                                pixel_height: 0,
                            })
                            .map_err(|_| terminal_error())?;
                        *existing.cols.lock().unwrap_or_else(|e| e.into_inner()) = target_cols;
                        *existing.rows.lock().unwrap_or_else(|e| e.into_inner()) = target_rows;
                        if let Ok(mut mirror) = existing.terminal_mirror.lock() {
                            mirror.set_size(
                                std::num::NonZeroU16::new(target_rows).unwrap_or(std::num::NonZeroU16::MIN),
                                std::num::NonZeroU16::new(target_cols).unwrap_or(std::num::NonZeroU16::MIN),
                            );
                        }
                    }
                    *existing.updated_at.lock().unwrap_or_else(|e| e.into_inner()) = now_iso();
                    *existing
                        .last_opened_at
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = crate::todo::iso_now_ms();
                    return Ok(Some(existing.snapshot()));
                }
            }
            let session = spawn(&thread_id, &terminal_id, &cwd, cols, rows, &env, stream)?;
            session.emit(json!({"type": "started", "snapshot": session.snapshot()}));
            Ok(Some(session.snapshot()))
        }
        "terminal.restart" => {
            let session = find_session(payload)?;
            let cwd = string_field(payload, "cwd")?.to_string();
            let cols = dim(payload, "cols", MIN_COLS, MAX_COLS, 80)?;
            let rows = dim(payload, "rows", MIN_ROWS, MAX_ROWS, 24)?;
            let env = {
                let merged = env_pairs(payload);
                if merged.is_empty() {
                    session
                        .env
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                } else {
                    merged
                }
            };
            session.retired.store(true, Ordering::Relaxed);
            session.output_batch.1.notify_all();
            terminate_process_tree(&session);
            let fresh = spawn(
                &session.thread_id,
                &session.terminal_id,
                &cwd,
                cols,
                rows,
                &env,
                session.stream_output.load(Ordering::Relaxed),
            )?;
            // Replace the stored session wholesale; the key is identical.
            STORE
                .sessions
                .lock()
                .unwrap()
                .insert(fresh.key(), Arc::clone(&fresh));
            fresh.emit(json!({"type": "restarted", "snapshot": fresh.snapshot()}));
            Ok(Some(fresh.snapshot()))
        }
        "terminal.write" => {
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
            if payload
                .get("onlyIfIdle")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                && *session.status.lock().unwrap_or_else(|e| e.into_inner()) == "running"
                && session_activity_busy(&session, now_ms())
            {
                return Err(WsErr("terminal is busy".to_string(), Some("TERMINAL_BUSY")));
            }
            let mut w = session.writer.lock().unwrap_or_else(|e| e.into_inner());
            w.write_all(data.as_bytes())
                .and_then(|_| w.flush())
                .map_err(|_| terminal_error())?;
            session.last_input_ms.store(now_ms(), Ordering::Relaxed);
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
            let cols = dim(payload, "cols", MIN_COLS, MAX_COLS, 80)?;
            let rows = dim(payload, "rows", MIN_ROWS, MAX_ROWS, 24)?;
            session
                .master
                .lock()
                .unwrap()
                .resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|_| terminal_error())?;
            *session.cols.lock().unwrap_or_else(|e| e.into_inner()) = cols;
            *session.rows.lock().unwrap_or_else(|e| e.into_inner()) = rows;
            if let Ok(mut mirror) = session.terminal_mirror.lock() {
                mirror.set_size(
                    std::num::NonZeroU16::new(rows).unwrap_or(std::num::NonZeroU16::MIN),
                    std::num::NonZeroU16::new(cols).unwrap_or(std::num::NonZeroU16::MIN),
                );
            }
            Ok(None)
        }
        "terminal.clear" => {
            let session = find_session(payload)?;
            session
                .history
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            if let Ok(mut mirror) = session.terminal_mirror.lock() {
                mirror.process(b"[H[2J[3J");
            }
            session.emit(json!({"type": "cleared"}));
            Ok(None)
        }
        "terminal.close" => {
            let thread_id = string_field(payload, "threadId")?.to_string();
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
            let key = format!("{thread_id}:{terminal_id}");
            let session = STORE
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&key);
            let Some(session) = session else {
                return Err(WsErr(format!("Unknown terminal: {key}"), Some("NOT_FOUND")));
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
    fn utf8_stream_decoder_preserves_split_multibyte_characters() {
        let mut decoder = Utf8StreamDecoder::default();
        let euro = "€".as_bytes();
        assert_eq!(decoder.push(&euro[..1]), "");
        assert_eq!(decoder.push(&euro[1..]), "€");
        assert_eq!(decoder.push(&[0xff]), "�");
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
}
