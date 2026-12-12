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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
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

/// Lifecycle cleanup: close every terminal session a thread owns. Deletion
/// never leaves the shell processes behind; history cleanup follows the same
/// path as an explicit `terminal.close` without the idle guard.
pub(crate) fn close_thread_sessions(thread_id: &str) {
    let prefix = format!("{thread_id}:");
    let keys: Vec<String> = STORE
        .sessions
        .lock()
        .unwrap()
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
            let _ = session
                .child
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .kill();
        }
    }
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
    updated_at: Mutex<String>,
}

impl Session {
    fn key(&self) -> String {
        format!("{}:{}", self.thread_id, self.terminal_id)
    }

    fn snapshot(&self) -> Value {
        let status = *self.status.lock().unwrap_or_else(|e| e.into_inner());
        let (code, signal) = *self.exit.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "threadId": self.thread_id,
            "terminalId": self.terminal_id,
            "cwd": self.cwd.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            "status": status,
            "pid": if status == "exited" { Value::Null } else { json!(self.pid) },
            "history": self.history.lock().unwrap_or_else(|e| e.into_inner()).clone(),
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

fn string_field<'a>(payload: &'a Value, key: &str) -> Result<&'a str, WsErr> {
    payload
        .get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| WsErr(format!("{key} is required"), Some("VALIDATION")))
}

fn session_key(payload: &Value) -> Result<(String, String), WsErr> {
    let thread_id = string_field(payload, "threadId")?.to_string();
    let terminal_id = payload
        .get("terminalId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty() && s.len() <= 128)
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
        updated_at: Mutex::new(now_iso()),
    });
    // Drain the pty into history and live events on a dedicated thread.
    let drain = Arc::clone(&session);
    std::thread::spawn(move || {
        let mut buf = [0u8; 16_384];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let data = String::from_utf8_lossy(&buf[..n]).to_string();
                    // Interactive PowerShell/PSReadLine asks for the cursor position
                    // before printing its first prompt. xterm.js answers this in the
                    // upstream app; without at least a valid CPR the shell waits
                    // forever and terminal input never executes. This lightweight
                    // terminal has no cursor model yet, so report the home position.
                    if data.contains("\u{1b}[6n") {
                        if let Ok(mut writer) = drain.writer.lock() {
                            let _ = writer.write_all(b"\x1b[1;1R");
                            let _ = writer.flush();
                        }
                    }
                    {
                        let mut history = drain.history.lock().unwrap_or_else(|e| e.into_inner());
                        history.push_str(&data);
                        if history.len() > HISTORY_MAX {
                            let cut = history.len() - HISTORY_MAX;
                            let cut = history.ceil_char_boundary(cut);
                            history.drain(..cut);
                        }
                    }
                    if drain.stream_output.load(Ordering::Relaxed)
                        && !drain.retired.load(Ordering::Relaxed)
                    {
                        drain.emit(json!({"type": "output", "data": data, "byteLength": n}));
                    }
                }
            }
        }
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
        let _ = old.child.lock().unwrap_or_else(|e| e.into_inner()).kill();
    }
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
                    }
                    *existing.updated_at.lock().unwrap_or_else(|e| e.into_inner()) = now_iso();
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
            let _ = session
                .child
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .kill();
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
            {
                return Ok(None);
            }
            let mut w = session.writer.lock().unwrap_or_else(|e| e.into_inner());
            w.write_all(data.as_bytes())
                .and_then(|_| w.flush())
                .map_err(|_| terminal_error())?;
            Ok(None)
        }
        "terminal.ackOutput" => {
            let _session = find_session(payload)?;
            payload
                .get("bytes")
                .and_then(|v| v.as_u64())
                .filter(|b| *b >= 1 && *b <= ACK_MAX)
                .ok_or_else(|| {
                    WsErr(
                        format!("bytes must be an integer between 1 and {ACK_MAX}"),
                        Some("VALIDATION"),
                    )
                })?;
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
            Ok(None)
        }
        "terminal.clear" => {
            let session = find_session(payload)?;
            session
                .history
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            session.emit(json!({"type": "cleared"}));
            Ok(None)
        }
        "terminal.close" => {
            let (thread_id, terminal_id) = session_key(payload)?;
            let key = format!("{thread_id}:{terminal_id}");
            let session = STORE
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&key);
            let Some(session) = session else {
                return Err(WsErr(format!("Unknown terminal: {key}"), Some("NOT_FOUND")));
            };
            if payload
                .get("onlyIfIdle")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                && *session.status.lock().unwrap_or_else(|e| e.into_inner()) == "running"
            {
                STORE
                    .sessions
                    .lock()
                    .unwrap()
                    .insert(key, Arc::clone(&session));
                return Err(WsErr("terminal is busy".to_string(), Some("TERMINAL_BUSY")));
            }
            let _ = session
                .child
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .kill();
            if payload
                .get("deleteHistory")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                session
                    .history
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
            }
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
}
