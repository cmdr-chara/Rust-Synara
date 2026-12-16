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

pub fn stop_dev_server(payload: &Value) -> Result<Value, WsErr> {
    let project_id = payload
        .get("projectId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err("projectId is required"))?;
    // Remove from the registry before teardown so the child watcher cannot
    // treat the deliberate stop as an unexpected exit.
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
            Ok(json!({ "stopped": true }))
        }
        None => Ok(json!({ "stopped": false })),
    }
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
}
