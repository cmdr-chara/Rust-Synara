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
use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

use crate::todo::WsErr;

fn err(msg: impl Into<String>) -> WsErr {
    WsErr(msg.into(), Some("FILE_IO"))
}

struct DevServer {
    generation: u64,
    command: String,
    cwd: String,
    child: Mutex<Option<Child>>,
    pid: u32,
    started_at: String,
}

static SERVERS: LazyLock<Mutex<HashMap<String, DevServer>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
static EVENTS: LazyLock<broadcast::Sender<Value>> = LazyLock::new(|| broadcast::channel(64).0);

pub fn subscribe() -> broadcast::Receiver<Value> {
    EVENTS.subscribe()
}

fn broadcast(event: Value) {
    let _ = EVENTS.send(event);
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

/// Desktop updater safety: any manager entry represents a child process whose
/// lifetime is owned by this backend. The watcher reaps exited entries, so a
/// nonempty map is active work even before the startup probe flips to running.
pub fn has_active_dev_servers() -> bool {
    SERVERS
        .lock()
        .map(|servers| !servers.is_empty())
        .unwrap_or(true)
}

fn teardown_server(server: DevServer) {
    if let Some(mut child) = server
        .child
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        crate::process_command::terminate_process_tree_id(server.pid);
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Monitor a spawned child: on exit, drop the server and broadcast removal.
/// Guarded by generation so a deliberate replacement or stop cannot be
/// mistaken for a crash by an older watcher.
fn watch_child(project_id: String, generation: u64) {
    tokio::spawn(async move {
        loop {
            let exited = {
                let servers = SERVERS.lock().unwrap_or_else(|e| e.into_inner());
                match servers.get(&project_id) {
                    Some(s) if s.generation == generation => {
                        let mut slot = s.child.lock().unwrap_or_else(|e| e.into_inner());
                        match slot.as_mut() {
                            Some(child) => match child.try_wait() {
                                Ok(Some(_)) => true,
                                Ok(None) => false,
                                Err(_) => true,
                            },
                            None => true,
                        }
                    }
                    _ => return,
                }
            };
            if exited {
                let removed = {
                    let mut servers = SERVERS.lock().unwrap_or_else(|e| e.into_inner());
                    if servers.get(&project_id).map(|s| s.generation) == Some(generation) {
                        servers.remove(&project_id)
                    } else {
                        None
                    }
                };
                if removed.is_some() {
                    broadcast(json!({
                        "type": "removed",
                        "projectId": project_id,
                        "reason": "exited",
                    }));
                }
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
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
    let previous = {
        let mut servers = SERVERS.lock().unwrap_or_else(|e| e.into_inner());
        servers.remove(&project_id)
    };
    if let Some(previous) = previous {
        teardown_server(previous);
    }

    let child = crate::process_command::spawn_shell_child(&command, &cwd, &env)
        .map_err(|e| err(format!("cannot spawn dev server: {e}")))?;
    let pid = child.id();
    let started_at = iso_now();
    let server = DevServer {
        generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
        command,
        cwd: cwd_raw.to_string(),
        child: Mutex::new(Some(child)),
        pid,
        started_at,
    };
    let generation = server.generation;
    let (out, raced) = {
        let mut servers = SERVERS.lock().unwrap_or_else(|e| e.into_inner());
        let raced = servers.insert(project_id.clone(), server);
        let out = server_json(&project_id, servers.get(&project_id).unwrap());
        (out, raced)
    };
    if let Some(raced) = raced {
        teardown_server(raced);
    }
    broadcast(json!({"type": "upserted", "server": out}));
    watch_child(project_id, generation);
    Ok(json!({ "server": out }))
}

/// Remove a tracked dev server, publish a `stopped` removal, then tear the child
/// tree down. Registry removal happens before teardown so the child watcher
/// cannot mistake the deliberate stop for an unexpected exit.
fn stop_by_project_id(project_id: &str) -> bool {
    let removed = {
        let mut servers = SERVERS.lock().unwrap_or_else(|e| e.into_inner());
        servers.remove(project_id)
    };
    match removed {
        Some(server) => {
            broadcast(json!({
                "type": "removed",
                "projectId": project_id,
                "reason": "stopped",
            }));
            teardown_server(server);
            true
        }
        None => false,
    }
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
/// inside the run cwd.
pub(crate) fn local_server_matches_run(
    server_pid: u32,
    server_ppid: Option<u32>,
    server_cwd: Option<&str>,
    run_pid: u32,
    run_cwd: &str,
) -> bool {
    if server_pid == run_pid || server_ppid == Some(run_pid) {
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
    let removed: Vec<DevServer> = {
        let mut servers = SERVERS.lock().unwrap_or_else(|e| e.into_inner());
        servers.drain().map(|(_, server)| server).collect()
    };
    for server in removed {
        teardown_server(server);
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
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    crate::projects_fileops::iso8601(secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(windows)]
    const LONG_RUNNING: &str = "ping -n 30 127.0.0.1";
    #[cfg(not(windows))]
    const LONG_RUNNING: &str = "sleep 30";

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
    fn local_server_matches_run_uses_pid_lineage_and_cwd_containment() {
        // Exact pid ownership.
        assert!(local_server_matches_run(200, None, None, 200, "/repo/app"));
        // The listening child's parent is the tracked run shell.
        assert!(local_server_matches_run(
            200,
            Some(100),
            None,
            100,
            "/repo/app"
        ));
        // Nested listening children fall back to cwd containment.
        assert!(local_server_matches_run(
            200,
            Some(9),
            Some("/repo/app/packages/web"),
            100,
            "/repo/app"
        ));
        // Sibling folders sharing a prefix are not contained.
        assert!(!local_server_matches_run(
            200,
            Some(9),
            Some("/repo/app-other"),
            100,
            "/repo/app"
        ));
        // No pid lineage and no cwd cannot match.
        assert!(!local_server_matches_run(
            200,
            Some(9),
            None,
            100,
            "/repo/app"
        ));
        // Empty cwd is treated as unknown, never as a match-all.
        assert!(!local_server_matches_run(
            200,
            None,
            Some("   "),
            100,
            "/repo/app"
        ));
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
