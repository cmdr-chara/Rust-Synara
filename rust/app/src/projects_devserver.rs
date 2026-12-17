//! `projects.listDevServers` / `runDevServer` / `stopDevServer` /
//! `subscribeDevServerEvents` — background dev-server processes keyed by
//! project id. The server owns their lifecycle and broadcasts upsert/remove
//! events so every connected client stays in sync.
//!
//! `projects.subscribeFileChange` — per-request file watch stream polling
//! mtime; emits `changed`/`deleted` events for one workspace file.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, Once};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

use crate::todo::WsErr;

const DEV_SERVER_THREAD_PREFIX: &str = "dev-server:";
const DEV_SERVER_TERMINAL_ID: &str = "default";
const DEV_SERVER_TERMINAL_COLS: u16 = 120;
const DEV_SERVER_TERMINAL_ROWS: u16 = 30;

fn err(msg: impl Into<String>) -> WsErr {
    WsErr(msg.into(), Some("FILE_IO"))
}

struct DevServer {
    command: String,
    cwd: String,
    /// Upstream `ProjectDevServer.pid` is `NullOr(PositiveInt)`: a missing PTY
    /// pid stays null instead of being coerced to 0.
    pid: Option<u32>,
    started_at: String,
}

static SERVERS: LazyLock<Mutex<HashMap<String, DevServer>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static EVENTS: LazyLock<broadcast::Sender<Value>> = LazyLock::new(|| broadcast::channel(64).0);

pub fn subscribe() -> broadcast::Receiver<Value> {
    EVENTS.subscribe()
}

fn broadcast(event: Value) {
    let _ = EVENTS.send(event);
}

fn dev_server_thread_id(project_id: &str) -> String {
    format!("{DEV_SERVER_THREAD_PREFIX}{project_id}")
}

fn parse_dev_server_project_id(thread_id: &str) -> Option<&str> {
    thread_id
        .strip_prefix(DEV_SERVER_THREAD_PREFIX)
        .filter(|raw| !raw.is_empty())
}

fn close_dev_server_terminal(project_id: &str) {
    // Upstream closes the whole synthetic thread (no terminalId) so a replaced
    // or stopped run cannot leave another session behind on `dev-server:<id>`.
    let _ = crate::terminal::handle(
        "terminal.close",
        &json!({
            "threadId": dev_server_thread_id(project_id),
            "deleteHistory": true,
        }),
    );
}

fn handle_terminal_event(event: &Value) {
    match event.get("type").and_then(Value::as_str) {
        Some("exited") | Some("error") => {}
        _ => return,
    }
    let Some(thread_id) = event.get("threadId").and_then(Value::as_str) else {
        return;
    };
    let Some(project_id) = parse_dev_server_project_id(thread_id) else {
        return;
    };
    let removed = {
        let mut servers = SERVERS.lock().unwrap_or_else(|e| e.into_inner());
        servers.remove(project_id).is_some()
    };
    if removed {
        broadcast(json!({
            "type": "removed",
            "projectId": project_id,
            "reason": "exited",
        }));
    }
}

fn ensure_terminal_reaper() {
    static START: Once = Once::new();
    START.call_once(|| {
        let mut rx = crate::terminal::subscribe();
        std::thread::spawn(move || {
            loop {
                match rx.blocking_recv() {
                    Ok(event) => handle_terminal_event(&event),
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        });
    });
}

/// Upstream `snapshot.pid` is nullable; keep `null` null and never publish the
/// sentinel `0` as a real process id.
fn snapshot_pid(snapshot: &Value) -> Option<u32> {
    snapshot
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid > 0)
}

fn server_json(project_id: &str, s: &DevServer) -> Value {
    json!({
        "projectId": project_id,
        "command": s.command,
        "cwd": s.cwd,
        "pid": s.pid,
        "startedAt": s.started_at,
        "status": "running",
    })
}

fn snapshot_event() -> Value {
    let servers = SERVERS.lock().unwrap_or_else(|e| e.into_inner());
    json!({
        "type": "snapshot",
        "servers": servers.iter().map(|(id, s)| server_json(id, s)).collect::<Vec<_>>(),
    })
}

pub fn current_snapshot() -> Value {
    snapshot_event()
}

/// Desktop updater safety: any manager entry represents a terminal shell whose
/// lifetime is owned by this backend. The terminal event reaper removes exited
/// entries, so a nonempty map is active work.
pub fn has_active_dev_servers() -> bool {
    SERVERS
        .lock()
        .map(|servers| !servers.is_empty())
        .unwrap_or(true)
}

pub fn run_dev_server(payload: &Value) -> Result<Value, WsErr> {
    let project_id = payload
        .get("projectId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err("projectId is required"))?
        .to_string();
    let command = payload
        .get("command")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err("command is required"))?
        .to_string();
    let cwd_raw = payload
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err("cwd is required"))?;
    let cwd = PathBuf::from(cwd_raw);
    if !cwd.is_dir() {
        return Err(err(format!("cwd is not a directory: {}", cwd.display())));
    }

    let env: Vec<(String, String)> = payload
        .get("env")
        .and_then(|v| v.as_object())
        .map(|env| {
            env.iter()
                .filter_map(|(k, v)| v.as_str().map(|val| (k.clone(), val.to_string())))
                .collect()
        })
        .unwrap_or_default();

    // One server per project: a run request always replaces the existing
    // managed process with a fresh shell instead of returning the old one.
    ensure_terminal_reaper();
    let thread_id = dev_server_thread_id(&project_id);
    let existing = {
        let servers = SERVERS.lock().unwrap_or_else(|e| e.into_inner());
        servers.contains_key(&project_id)
    };
    if existing {
        // A deliberate close emits no exit event, so the reaper stays quiet
        // during the swap. A missing/closed session is ignored upstream so the
        // following open still lands in a fresh shell.
        close_dev_server_terminal(&project_id);
    }

    let mut open_payload = json!({
        "threadId": thread_id.as_str(),
        "terminalId": DEV_SERVER_TERMINAL_ID,
        "cwd": cwd_raw,
        "cols": DEV_SERVER_TERMINAL_COLS,
        "rows": DEV_SERVER_TERMINAL_ROWS,
        "streamOutput": false,
    });
    if !env.is_empty() {
        let env_object: serde_json::Map<String, Value> = env
            .into_iter()
            .map(|(key, value)| (key, Value::String(value)))
            .collect();
        open_payload["env"] = Value::Object(env_object);
    }
    let snapshot = crate::terminal::handle("terminal.open", &open_payload)?
        .ok_or_else(|| err("terminal open returned no snapshot"))?;

    crate::terminal::handle(
        "terminal.write",
        &json!({
            "threadId": thread_id.as_str(),
            "terminalId": DEV_SERVER_TERMINAL_ID,
            "data": format!("{command}\r"),
        }),
    )?;

    let pid = snapshot_pid(&snapshot);
    let server = DevServer {
        command,
        cwd: cwd_raw.to_string(),
        pid,
        started_at: iso_now(),
    };
    let out = server_json(&project_id, &server);
    {
        let mut servers = SERVERS.lock().unwrap_or_else(|e| e.into_inner());
        servers.insert(project_id.clone(), server);
    }
    broadcast(json!({"type": "upserted", "server": out}));
    Ok(json!({ "server": out }))
}

/// Remove a tracked dev server, publish a `stopped` removal, then close the
/// synthetic terminal. Registry removal happens before close so the terminal
/// event reaper cannot mistake the deliberate stop for an unexpected exit.
fn stop_by_project_id(project_id: &str) -> bool {
    let removed = {
        let mut servers = SERVERS.lock().unwrap_or_else(|e| e.into_inner());
        servers.remove(project_id).is_some()
    };
    if !removed {
        return false;
    }
    broadcast(json!({
        "type": "removed",
        "projectId": project_id,
        "reason": "stopped",
    }));
    close_dev_server_terminal(project_id);
    true
}

pub fn stop_dev_server(payload: &Value) -> Result<Value, WsErr> {
    let project_id = payload
        .get("projectId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err("projectId is required"))?;
    Ok(json!({ "stopped": stop_by_project_id(project_id) }))
}

/// Upstream `normalizeWorkspaceRootForComparison`: identity-normalize a root so
/// trailing separators, separator style, UNC prefixes, and (on Windows) casing
/// do not defeat comparison. The original display path is never mutated.
fn normalize_root_for_comparison(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let forward = trimmed.replace('\\', "/");
    let forward_bytes = forward.as_bytes();
    let is_windows_drive_root = forward_bytes.len() >= 3
        && forward_bytes[0].is_ascii_alphabetic()
        && forward_bytes[1] == b':'
        && forward[2..].bytes().all(|b| b == b'/');

    let has_unc_prefix = forward.starts_with("//");
    let prefix = if has_unc_prefix {
        "//"
    } else if forward.starts_with('/') {
        "/"
    } else {
        ""
    };

    let mut body = String::new();
    for ch in forward[prefix.len()..].chars() {
        if ch == '/' && body.ends_with('/') {
            continue;
        }
        body.push(ch);
    }
    let body = body.trim_end_matches('/');
    let normalized = if prefix.is_empty() {
        body.to_string()
    } else {
        format!("{prefix}{body}")
    };
    let mut final_value = if is_windows_drive_root {
        format!("{}/", &forward[..2])
    } else if !normalized.is_empty() {
        normalized
    } else {
        prefix.to_string()
    };
    // macOS exposes the same temporary/workspace location through both
    // `/var/...` and `/private/var/...` (and `/tmp` vs `/private/tmp`).
    if cfg!(target_os = "macos")
        && (final_value.starts_with("/private/var/") || final_value.starts_with("/private/tmp/"))
    {
        final_value = final_value["/private".len()..].to_string();
    }

    let windows_like = cfg!(windows)
        || (forward_bytes.len() >= 2
            && forward_bytes[0].is_ascii_alphabetic()
            && forward_bytes[1] == b':'
            && (forward_bytes.len() == 2 || forward_bytes[2] == b'/'))
        || trimmed.starts_with("\\\\")
        || trimmed.starts_with("//");
    if windows_like {
        final_value.to_lowercase()
    } else {
        final_value
    }
}

/// Upstream `isWorkspaceRootWithin`: `candidate` equals `ancestor` or nests
/// beneath it on a path-segment boundary, so `/a/app` is not inside `/a/ap`.
fn workspace_root_within(candidate: &str, ancestor: &str) -> bool {
    let candidate = normalize_root_for_comparison(candidate);
    let ancestor = normalize_root_for_comparison(ancestor);
    if candidate.is_empty() || ancestor.is_empty() {
        return false;
    }
    if candidate == ancestor {
        return true;
    }
    let prefix = if ancestor.ends_with('/') {
        ancestor.clone()
    } else {
        format!("{ancestor}/")
    };
    candidate.starts_with(&prefix)
}

/// Upstream `localServerMatchesRun`: a detected listener belongs to a tracked
/// run when its pid (or parent pid) is the run pid, or its resolved cwd sits
/// inside the run cwd. A run without a PTY pid falls back to cwd containment
/// only, matching the nullable upstream descriptor.
pub(crate) fn local_server_matches_run(
    server_pid: u32,
    server_ppid: Option<u32>,
    server_cwd: Option<&str>,
    run_pid: Option<u32>,
    run_cwd: &str,
) -> bool {
    if run_pid.is_some_and(|run_pid| server_pid == run_pid || server_ppid == Some(run_pid)) {
        return true;
    }
    match server_cwd.map(str::trim).filter(|cwd| !cwd.is_empty()) {
        Some(cwd) => workspace_root_within(cwd, run_cwd),
        None => false,
    }
}

/// Upstream `findProjectDevServerForLocalServer`: the tracked dev server that
/// owns a detected listener. Project ids are sorted so selection is stable
/// across the unordered Rust registry.
pub(crate) fn find_project_dev_server_for_local_server(
    local_pid: u32,
    local_ppid: Option<u32>,
    local_cwd: Option<&str>,
) -> Option<String> {
    let servers = SERVERS.lock().unwrap_or_else(|e| e.into_inner());
    let mut project_ids: Vec<String> = servers.keys().cloned().collect();
    project_ids.sort();
    project_ids.into_iter().find(|project_id| {
        servers.get(project_id).is_some_and(|server| {
            local_server_matches_run(local_pid, local_ppid, local_cwd, server.pid, &server.cwd)
        })
    })
}

/// `server.stopLocalServer` reconciliation: when the listener we just stopped is
/// attributed to a tracked project run, stop that run too so the registry and
/// event stream stay consistent. Returns the project id when one was stopped.
pub(crate) fn stop_tracked_dev_server_for_local_server(
    local_pid: u32,
    local_ppid: Option<u32>,
    local_cwd: Option<&str>,
) -> Option<String> {
    let project_id = find_project_dev_server_for_local_server(local_pid, local_ppid, local_cwd)?;
    stop_by_project_id(&project_id).then_some(project_id)
}

pub fn list_dev_servers() -> Result<Value, WsErr> {
    let servers = SERVERS.lock().unwrap_or_else(|e| e.into_inner());
    let list: Vec<Value> = servers.iter().map(|(id, s)| server_json(id, s)).collect();
    Ok(json!({ "servers": list }))
}

/// Stop every managed dev server on backend shutdown.
pub fn shutdown_all() {
    let project_ids: Vec<String> = {
        let mut servers = SERVERS.lock().unwrap_or_else(|e| e.into_inner());
        servers.drain().map(|(project_id, _)| project_id).collect()
    };
    for project_id in project_ids {
        close_dev_server_terminal(&project_id);
    }
}

/// Resolve the watch target and return (absolute path, display rel path).
/// Same containment rule as readFile.
fn resolve_watch(cwd: &Path, rel: &str) -> Result<(PathBuf, String), WsErr> {
    let cwd_canon = canon(cwd);
    let raw = PathBuf::from(rel);
    let (target, rel_out) = if raw.is_absolute() {
        let t = canon(&raw);
        if !t.starts_with(&cwd_canon) {
            return Err(err("path escapes the workspace"));
        }
        (t, rel.to_string())
    } else {
        let t = canon(&cwd.join(&raw));
        if !t.starts_with(&cwd_canon) {
            return Err(err("path escapes the workspace"));
        }
        (
            t.clone(),
            t.strip_prefix(&cwd_canon)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| rel.to_string()),
        )
    };
    Ok((target, rel_out))
}

fn canon(path: &Path) -> PathBuf {
    if let Ok(p) = path.canonicalize() {
        return p;
    }
    let mut dir = path.parent().map(Path::to_path_buf);
    while let Some(d) = dir {
        if let Ok(c) = d.canonicalize() {
            let rest = path.strip_prefix(&d).unwrap_or(path);
            return c.join(rest);
        }
        dir = d.parent().map(Path::to_path_buf);
    }
    path.to_path_buf()
}

fn mtime_ms(path: &Path) -> Option<u128> {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
}

/// Blocking poller driving one watch stream — the relay spawns it per request
/// and aborts on interrupt/disconnect.
pub async fn poll_watch(
    cwd: PathBuf,
    rel: String,
    mut emit: impl FnMut(Value) -> bool,
) -> Result<(), WsErr> {
    let (target, rel_out) = resolve_watch(&cwd, &rel)?;
    let mut last = mtime_ms(&target);
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let now = mtime_ms(&target);
        match (last, now) {
            (Some(prev), Some(cur)) if cur != prev => {
                last = now;
                if !emit(json!({
                    "type": "changed",
                    "relativePath": rel_out,
                    "mtimeMs": cur as f64,
                })) {
                    return Ok(());
                }
            }
            (Some(_), None) => {
                last = None;
                if !emit(json!({"type": "deleted", "relativePath": rel_out})) {
                    return Ok(());
                }
            }
            (None, Some(cur)) => {
                last = Some(cur);
                if !emit(json!({
                    "type": "changed",
                    "relativePath": rel_out,
                    "mtimeMs": cur as f64,
                })) {
                    return Ok(());
                }
            }
            _ => {}
        }
    }
}

fn iso_now() -> String {
    // Upstream uses `new Date().toISOString()` — millisecond precision.
    crate::todo::iso_now_ms()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(windows)]
    const LONG_RUNNING: &str = "ping -n 30 127.0.0.1";
    #[cfg(not(windows))]
    const LONG_RUNNING: &str = "sleep 30";
    #[cfg(windows)]
    const EXIT_AFTER_DELAY: &str = "Start-Sleep -Milliseconds 500; exit";
    #[cfg(not(windows))]
    const EXIT_AFTER_DELAY: &str = "sleep 1; exit";
    #[cfg(windows)]
    const ECHO_MARKER: &str = "Write-Output ('devserver-' + (40 + 2))";
    #[cfg(not(windows))]
    const ECHO_MARKER: &str = "echo devserver-$((40 + 2))";
    const MARKER_OUTPUT: &str = "devserver-42";
    #[cfg(windows)]
    const ENV_MARKER_COMMAND: &str = "Write-Output ('devserver-env-' + $env:SYNARA_DEV_ENV_MARKER)";
    #[cfg(not(windows))]
    const ENV_MARKER_COMMAND: &str = "echo devserver-env-$SYNARA_DEV_ENV_MARKER";
    const ENV_MARKER_OUTPUT: &str = "devserver-env-marker-42";

    /// `YYYY-MM-DDTHH:MM:SS.mmmZ` — upstream `Date#toISOString` shape.
    fn is_millisecond_iso(value: &str) -> bool {
        let bytes = value.as_bytes();
        bytes.len() == 24
            && bytes[4] == b'-'
            && bytes[7] == b'-'
            && bytes[10] == b'T'
            && bytes[13] == b':'
            && bytes[16] == b':'
            && bytes[19] == b'.'
            && bytes[23] == b'Z'
            && bytes
                .iter()
                .enumerate()
                .all(|(index, byte)| {
                    matches!(index, 4 | 7 | 10 | 13 | 16 | 19 | 23) || byte.is_ascii_digit()
                })
    }

    fn unique_project_id(prefix: &str) -> String {
        format!(
            "{prefix}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        )
    }

    fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if condition() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn project_listed(project_id: &str) -> bool {
        list_dev_servers()
            .ok()
            .and_then(|value| value["servers"].as_array().cloned())
            .is_some_and(|servers| {
                servers
                    .iter()
                    .any(|server| server["projectId"].as_str() == Some(project_id))
            })
    }

    fn drain_events(rx: &mut broadcast::Receiver<Value>, project_id: &str) -> Vec<Value> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            let matches = event
                .get("projectId")
                .and_then(Value::as_str)
                .is_some_and(|id| id == project_id)
                || event
                    .get("server")
                    .and_then(|server| server.get("projectId"))
                    .and_then(Value::as_str)
                    .is_some_and(|id| id == project_id);
            if matches {
                events.push(event);
            }
        }
        events
    }

    #[test]
    fn run_validates_inputs_and_cwd() {
        let missing_command = run_dev_server(&json!({"projectId": "p"}));
        assert!(missing_command.is_err());
        let missing_cwd = run_dev_server(&json!({"projectId": "p", "command": "echo"}));
        assert!(missing_cwd.is_err());
        let bad_cwd = std::env::temp_dir().join("synara-devserver-missing-dir");
        let invalid_cwd = run_dev_server(&json!({
            "projectId": "p",
            "command": "echo",
            "cwd": bad_cwd.to_string_lossy(),
        }));
        assert!(invalid_cwd.is_err());
    }

    #[tokio::test]
    async fn run_replaces_existing_server_and_stop_publishes_removed() {
        let project_id = format!("devserver-test-{}", std::process::id());
        let payload = json!({
            "projectId": project_id,
            "command": LONG_RUNNING,
            "cwd": std::env::temp_dir().to_string_lossy(),
        });
        let mut rx = subscribe();

        let first = run_dev_server(&payload).expect("first run");
        assert_eq!(first["server"]["status"], "running");
        assert_eq!(first["server"]["projectId"], project_id.as_str());
        let first_pid = first["server"]["pid"].as_u64().expect("pid");

        let second = run_dev_server(&payload).expect("second run");
        let second_pid = second["server"]["pid"].as_u64().expect("pid");
        assert_ne!(
            first_pid, second_pid,
            "run must replace the managed process"
        );

        let events = drain_events(&mut rx, &project_id);
        let upserts = events
            .iter()
            .filter(|event| event.get("type").and_then(Value::as_str) == Some("upserted"))
            .count();
        let removals = events
            .iter()
            .filter(|event| event.get("type").and_then(Value::as_str) == Some("removed"))
            .count();
        assert_eq!(upserts, 2);
        assert_eq!(removals, 0);

        let stopped = stop_dev_server(&json!({"projectId": project_id})).expect("stop");
        assert_eq!(stopped["stopped"], true);
        let events = drain_events(&mut rx, &project_id);
        assert!(events.iter().any(|event| {
            event.get("type").and_then(Value::as_str) == Some("removed")
                && event.get("reason").and_then(Value::as_str) == Some("stopped")
        }));

        let again = stop_dev_server(&json!({"projectId": project_id})).expect("stop again");
        assert_eq!(again["stopped"], false);
    }

    #[test]
    fn run_uses_synthetic_headless_terminal_and_writes_the_command() {
        let project_id = unique_project_id("devserver-pty");
        let thread_id = dev_server_thread_id(&project_id);
        let mut terminal_events = crate::terminal::subscribe();
        let payload = json!({
            "projectId": project_id,
            "command": ECHO_MARKER,
            "cwd": std::env::temp_dir().to_string_lossy(),
        });

        let started = run_dev_server(&payload).expect("run");
        let pid = started["server"]["pid"].as_u64().expect("pid") as u32;
        assert!(pid > 0);
        assert_eq!(started["server"]["projectId"], project_id.as_str());
        assert_eq!(started["server"]["command"], ECHO_MARKER);
        assert_eq!(started["server"]["status"], "running");
        assert!(
            !started["server"]["startedAt"]
                .as_str()
                .unwrap_or("")
                .is_empty()
        );

        let mut probe = None;
        assert!(
            wait_until(Duration::from_secs(10), || {
                probe = crate::terminal::test_session_probe(&thread_id, "default");
                probe
                    .as_ref()
                    .and_then(|value| value["history"].as_str())
                    .is_some_and(|history| history.contains(MARKER_OUTPUT))
            }),
            "dev server command did not execute in the synthetic PTY terminal"
        );
        let probe = probe.expect("terminal probe");
        assert_eq!(probe["threadId"], thread_id.as_str());
        assert_eq!(probe["terminalId"], "default");
        assert_eq!(probe["cols"], 120);
        assert_eq!(probe["rows"], 30);
        assert_eq!(probe["streamOutput"], false);
        assert_eq!(probe["pid"].as_u64(), Some(pid as u64));

        let mut saw_started = false;
        while let Ok(event) = terminal_events.try_recv() {
            if event["threadId"].as_str() == Some(thread_id.as_str()) {
                match event["type"].as_str() {
                    Some("started") => saw_started = true,
                    Some("output") => {
                        panic!("headless dev server terminal must not stream output events")
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_started, "expected synthetic terminal started event");

        let stopped = stop_dev_server(&json!({"projectId": project_id})).expect("stop");
        assert_eq!(stopped["stopped"], true);
        assert!(
            crate::terminal::test_session_probe(&thread_id, "default").is_none(),
            "stop must close the synthetic terminal"
        );
    }

    #[test]
    fn run_forwards_env_unchanged_to_the_managed_terminal() {
        let project_id = unique_project_id("devserver-env");
        let thread_id = dev_server_thread_id(&project_id);
        let payload = json!({
            "projectId": project_id,
            "command": ENV_MARKER_COMMAND,
            "cwd": std::env::temp_dir().to_string_lossy(),
            "env": {
                "SYNARA_DEV_ENV_MARKER": "marker-42",
            },
        });

        let started = run_dev_server(&payload).expect("run");
        assert_eq!(started["server"]["projectId"], project_id.as_str());
        assert!(
            wait_until(Duration::from_secs(10), || {
                crate::terminal::test_session_probe(&thread_id, DEV_SERVER_TERMINAL_ID)
                    .as_ref()
                    .and_then(|value| value["history"].as_str())
                    .is_some_and(|history| history.contains(ENV_MARKER_OUTPUT))
            }),
            "project.runDevServer must forward env through terminal.open to the PTY"
        );

        let stopped = stop_dev_server(&json!({"projectId": project_id})).expect("stop");
        assert_eq!(stopped["stopped"], true);
        assert!(
            crate::terminal::test_session_probe(&thread_id, DEV_SERVER_TERMINAL_ID).is_none()
        );
    }

    #[test]
    fn terminal_spawn_error_event_reaps_a_tracked_dev_server_entry() {
        let project_id = unique_project_id("devserver-reap-spawn-error");
        let thread_id = dev_server_thread_id(&project_id);
        ensure_terminal_reaper();
        {
            let mut servers = SERVERS.lock().unwrap_or_else(|e| e.into_inner());
            servers.insert(
                project_id.clone(),
                DevServer {
                    command: "stale replacement".into(),
                    cwd: std::env::temp_dir().to_string_lossy().into_owned(),
                    pid: Some(12345),
                    started_at: iso_now(),
                },
            );
        }
        let mut dev_events = subscribe();

        let snapshot = crate::terminal::with_forced_spawn_failure(|| {
            crate::terminal::handle(
                "terminal.open",
                &json!({
                    "threadId": thread_id,
                    "terminalId": DEV_SERVER_TERMINAL_ID,
                    "cwd": std::env::temp_dir().to_string_lossy(),
                    "streamOutput": false,
                }),
            )
        })
        .expect("spawn failure still resolves terminal.open with an error snapshot")
        .expect("snapshot");
        assert_eq!(snapshot["status"], "error");
        assert!(snapshot["pid"].is_null());

        let mut events = Vec::new();
        assert!(
            wait_until(Duration::from_secs(5), || {
                events.extend(drain_events(&mut dev_events, &project_id));
                events.iter().any(|event| {
                    event["type"].as_str() == Some("removed")
                        && event["reason"].as_str() == Some("exited")
                })
            }),
            "the terminal error event must reap the registered dev server"
        );
        assert!(!project_listed(&project_id));
        assert_eq!(
            stop_dev_server(&json!({"projectId": project_id})).expect("stop after reap")["stopped"],
            false
        );
        assert_eq!(
            crate::terminal::test_session_probe(&thread_id, DEV_SERVER_TERMINAL_ID)
                .expect("a failed open keeps the error-state session registered")["status"],
            "error"
        );
        crate::terminal::handle(
            "terminal.close",
            &json!({
                "threadId": thread_id,
                "terminalId": DEV_SERVER_TERMINAL_ID,
                "deleteHistory": true,
            }),
        )
        .expect("close errored dev-server session");
        assert!(crate::terminal::test_session_probe(&thread_id, DEV_SERVER_TERMINAL_ID).is_none());
    }

    #[test]
    fn run_replaces_pty_and_ignores_missing_terminal_on_close() {
        let project_id = unique_project_id("devserver-replace-pty");
        let thread_id = dev_server_thread_id(&project_id);
        let payload = json!({
            "projectId": project_id,
            "command": LONG_RUNNING,
            "cwd": std::env::temp_dir().to_string_lossy(),
        });

        let first = run_dev_server(&payload).expect("first run");
        let first_pid = first["server"]["pid"].as_u64().expect("pid") as u32;
        assert!(wait_until(Duration::from_secs(5), || {
            crate::terminal::test_session_probe(&thread_id, "default")
                .is_some_and(|probe| probe["pid"].as_u64() == Some(first_pid as u64))
        }));

        let second = run_dev_server(&payload).expect("second run");
        let second_pid = second["server"]["pid"].as_u64().expect("pid") as u32;
        assert_ne!(first_pid, second_pid, "replacement must open a new PTY");
        assert!(wait_until(Duration::from_secs(5), || {
            crate::terminal::test_session_probe(&thread_id, "default")
                .is_some_and(|probe| probe["pid"].as_u64() == Some(second_pid as u64))
        }));

        // Simulate a missing session at replacement: close failure is ignored
        // and the following open still creates a fresh shell.
        crate::terminal::handle(
            "terminal.close",
            &json!({
                "threadId": thread_id,
                "terminalId": "default",
                "deleteHistory": true,
            }),
        )
        .expect("close tracked terminal");
        assert!(crate::terminal::test_session_probe(&thread_id, "default").is_none());

        let third = run_dev_server(&payload).expect("third run");
        let third_pid = third["server"]["pid"].as_u64().expect("pid") as u32;
        assert_ne!(second_pid, third_pid);
        assert!(wait_until(Duration::from_secs(5), || {
            crate::terminal::test_session_probe(&thread_id, "default")
                .is_some_and(|probe| probe["pid"].as_u64() == Some(third_pid as u64))
        }));

        let stopped = stop_dev_server(&json!({"projectId": project_id})).expect("stop");
        assert_eq!(stopped["stopped"], true);
        assert!(crate::terminal::test_session_probe(&thread_id, "default").is_none());
    }

    fn open_synthetic_session(thread_id: &str, terminal_id: &str) {
        crate::terminal::handle(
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
        .expect("open synthetic session");
    }

    #[test]
    fn replacement_and_stop_close_every_session_on_the_synthetic_thread() {
        let project_id = unique_project_id("devserver-wide-close");
        let thread_id = dev_server_thread_id(&project_id);
        let payload = json!({
            "projectId": project_id,
            "command": LONG_RUNNING,
            "cwd": std::env::temp_dir().to_string_lossy(),
        });

        run_dev_server(&payload).expect("first run");
        assert!(wait_until(Duration::from_secs(5), || {
            crate::terminal::test_session_probe(&thread_id, DEV_SERVER_TERMINAL_ID).is_some()
        }));

        // The no-terminalId close upstream uses for replacement must clear a
        // second session that landed on the same synthetic thread.
        open_synthetic_session(&thread_id, "extra");
        run_dev_server(&payload).expect("second run");
        assert!(
            crate::terminal::test_session_probe(&thread_id, "extra").is_none(),
            "replacement must close the whole synthetic thread, not just `default`"
        );
        assert!(
            crate::terminal::test_session_probe(&thread_id, DEV_SERVER_TERMINAL_ID).is_some()
        );

        open_synthetic_session(&thread_id, "extra-stop");
        let stopped = stop_dev_server(&json!({"projectId": project_id})).expect("stop");
        assert_eq!(stopped["stopped"], true);
        assert!(
            crate::terminal::test_session_probe(&thread_id, "extra-stop").is_none(),
            "stop must close the whole synthetic thread, not just `default`"
        );
        assert!(
            crate::terminal::test_session_probe(&thread_id, DEV_SERVER_TERMINAL_ID).is_none()
        );
    }

    #[test]
    fn stop_removes_registry_before_closing_and_only_reports_stopped() {
        let project_id = unique_project_id("devserver-stop-order");
        let thread_id = dev_server_thread_id(&project_id);
        let payload = json!({
            "projectId": project_id,
            "command": LONG_RUNNING,
            "cwd": std::env::temp_dir().to_string_lossy(),
        });
        let mut dev_events = subscribe();
        let mut terminal_events = crate::terminal::subscribe();

        run_dev_server(&payload).expect("run");
        let stopped = stop_dev_server(&json!({"projectId": project_id})).expect("stop");
        assert_eq!(stopped["stopped"], true);

        let events = drain_events(&mut dev_events, &project_id);
        let removals: Vec<&Value> = events
            .iter()
            .filter(|event| event["type"].as_str() == Some("removed"))
            .collect();
        assert_eq!(removals.len(), 1);
        assert_eq!(removals[0]["reason"], "stopped");
        assert!(
            removals
                .iter()
                .all(|event| event["reason"].as_str() == Some("stopped")),
            "deliberate stop must not be reported as exited"
        );
        assert!(!project_listed(&project_id));
        assert!(crate::terminal::test_session_probe(&thread_id, "default").is_none());

        // A late exit event arriving after registry removal is ignored.
        handle_terminal_event(&json!({
            "type": "exited",
            "threadId": thread_id.as_str(),
            "terminalId": "default",
        }));
        std::thread::sleep(Duration::from_millis(100));
        assert!(drain_events(&mut dev_events, &project_id).is_empty());
        while let Ok(event) = terminal_events.try_recv() {
            if event["threadId"].as_str() == Some(thread_id.as_str()) {
                assert!(
                    !matches!(event["type"].as_str(), Some("exited") | Some("error")),
                    "deliberate close must not emit a terminal exit event"
                );
            }
        }
        assert_eq!(
            stop_dev_server(&json!({"projectId": project_id})).expect("stop again")["stopped"],
            false
        );
    }

    #[test]
    fn terminal_exit_event_reaps_tracked_entry() {
        let project_id = unique_project_id("devserver-reap-exit");
        let thread_id = dev_server_thread_id(&project_id);
        let mut dev_events = subscribe();
        let payload = json!({
            "projectId": project_id,
            "command": EXIT_AFTER_DELAY,
            "cwd": std::env::temp_dir().to_string_lossy(),
        });

        run_dev_server(&payload).expect("run");
        assert!(
            wait_until(Duration::from_secs(10), || !project_listed(&project_id)),
            "terminal exited event must reap the tracked dev server"
        );
        let events = drain_events(&mut dev_events, &project_id);
        assert!(events.iter().any(|event| {
            event["type"].as_str() == Some("removed")
                && event["reason"].as_str() == Some("exited")
                && event["projectId"].as_str() == Some(project_id.as_str())
        }));
        assert_eq!(
            stop_dev_server(&json!({"projectId": project_id})).expect("stop after reap")["stopped"],
            false
        );
        let probe = crate::terminal::test_session_probe(&thread_id, "default")
            .expect("exited terminal session remains until closed");
        assert_eq!(probe["status"], "exited");
        close_dev_server_terminal(&project_id);
        assert!(crate::terminal::test_session_probe(&thread_id, "default").is_none());
    }

    #[test]
    fn terminal_error_event_reaps_only_synthetic_project_ids() {
        assert_eq!(
            parse_dev_server_project_id("dev-server:project-1"),
            Some("project-1")
        );
        assert_eq!(parse_dev_server_project_id("dev-server:"), None);
        assert_eq!(parse_dev_server_project_id("thread:project-1"), None);

        let project_id = unique_project_id("devserver-reap-error");
        let thread_id = dev_server_thread_id(&project_id);
        let payload = json!({
            "projectId": project_id,
            "command": LONG_RUNNING,
            "cwd": std::env::temp_dir().to_string_lossy(),
        });
        run_dev_server(&payload).expect("run");
        let mut dev_events = subscribe();

        handle_terminal_event(&json!({
            "type": "exited",
            "threadId": format!("thread:{project_id}"),
            "terminalId": "default",
        }));
        assert!(project_listed(&project_id));

        handle_terminal_event(&json!({
            "type": "error",
            "threadId": thread_id.as_str(),
            "terminalId": "default",
            "message": "terminal failed",
        }));
        let events = drain_events(&mut dev_events, &project_id);
        assert!(events.iter().any(|event| {
            event["type"].as_str() == Some("removed")
                && event["reason"].as_str() == Some("exited")
                && event["projectId"].as_str() == Some(project_id.as_str())
        }));
        assert!(!project_listed(&project_id));
        assert_eq!(
            stop_dev_server(&json!({"projectId": project_id})).expect("stop after reap")["stopped"],
            false
        );
        close_dev_server_terminal(&project_id);
        assert!(crate::terminal::test_session_probe(&thread_id, "default").is_none());
    }

    #[test]
    fn local_server_matches_run_uses_pid_lineage_and_cwd_containment() {
        // Exact pid ownership.
        assert!(local_server_matches_run(
            200,
            None,
            None,
            Some(200),
            "/repo/app"
        ));
        // The listening child's parent is the tracked run shell.
        assert!(local_server_matches_run(
            200,
            Some(100),
            None,
            Some(100),
            "/repo/app"
        ));
        // Nested listening children fall back to cwd containment.
        assert!(local_server_matches_run(
            200,
            Some(9),
            Some("/repo/app/packages/web"),
            Some(100),
            "/repo/app"
        ));
        // Sibling folders sharing a prefix are not contained.
        assert!(!local_server_matches_run(
            200,
            Some(9),
            Some("/repo/app-other"),
            Some(100),
            "/repo/app"
        ));
        // No pid lineage and no cwd cannot match.
        assert!(!local_server_matches_run(
            200,
            Some(9),
            None,
            Some(100),
            "/repo/app"
        ));
        // Empty cwd is treated as unknown, never as a match-all.
        assert!(!local_server_matches_run(
            200,
            None,
            Some("   "),
            Some(100),
            "/repo/app"
        ));
        // A null run pid only matches through cwd containment.
        assert!(local_server_matches_run(
            200,
            None,
            Some("/repo/app/web"),
            None,
            "/repo/app"
        ));
        assert!(!local_server_matches_run(200, None, None, None, "/repo/app"));
    }

    #[test]
    fn dev_server_pid_preserves_null_and_positive_values() {
        assert_eq!(snapshot_pid(&json!({"pid": null})), None);
        assert_eq!(snapshot_pid(&json!({"pid": 0})), None);
        assert_eq!(snapshot_pid(&json!({"pid": 4321})), Some(4321));

        let descriptor = DevServer {
            command: "npm run dev".into(),
            cwd: "/repo/app".into(),
            pid: None,
            started_at: "2026-01-01T00:00:00.000Z".into(),
        };
        let value = server_json("project-1", &descriptor);
        assert!(value["pid"].is_null(), "a missing PTY pid must stay null");
    }

    #[test]
    fn dev_server_started_at_has_millisecond_precision() {
        let stamp = iso_now();
        assert!(
            is_millisecond_iso(&stamp),
            "startedAt must be millisecond ISO, got {stamp}"
        );
    }

    #[test]
    fn workspace_root_comparison_normalizes_separators_and_case() {
        assert!(workspace_root_within("/repo/app/", "/repo/app"));
        assert!(workspace_root_within(
            "/repo/app/packages/web",
            "/repo/app/"
        ));
        assert!(!workspace_root_within("/repo/app-other", "/repo/app"));
        assert!(workspace_root_within("C:\\repo\\app\\web", "C:\\repo\\app"));
        assert!(workspace_root_within("c:/REPO/APP", "C:/repo/app"));
    }

    #[tokio::test]
    async fn tracked_run_is_found_and_stopped_for_matching_local_listener() {
        let project_id = format!("devserver-reconcile-{}", std::process::id());
        let cwd = std::env::temp_dir().join(&project_id);
        std::fs::create_dir_all(&cwd).expect("temp cwd");
        let payload = json!({
            "projectId": project_id,
            "command": LONG_RUNNING,
            "cwd": cwd.to_string_lossy(),
        });
        let mut rx = subscribe();

        let started = run_dev_server(&payload).expect("run");
        let pid = started["server"]["pid"].as_u64().expect("pid") as u32;

        // The listening pid is the tracked run pid: ownership matches by lineage
        // regardless of cwd.
        assert_eq!(
            find_project_dev_server_for_local_server(pid, None, None).as_deref(),
            Some(project_id.as_str())
        );
        // An unrelated pid with a cwd that no tracked run contains does not match.
        assert_eq!(
            find_project_dev_server_for_local_server(
                u32::MAX,
                None,
                Some("/synara-no-such-tracked-root")
            ),
            None
        );

        let stopped = stop_tracked_dev_server_for_local_server(pid, None, None);
        assert_eq!(stopped.as_deref(), Some(project_id.as_str()));

        let events = drain_events(&mut rx, &project_id);
        assert!(events.iter().any(|event| {
            event.get("type").and_then(Value::as_str) == Some("removed")
                && event.get("reason").and_then(Value::as_str) == Some("stopped")
        }));
        let listed = list_dev_servers().expect("list");
        assert!(
            listed["servers"]
                .as_array()
                .expect("servers")
                .iter()
                .all(|server| server["projectId"] != project_id.as_str())
        );
        // A second reconciliation finds nothing left to stop.
        assert_eq!(
            stop_tracked_dev_server_for_local_server(pid, None, None),
            None
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }
}
