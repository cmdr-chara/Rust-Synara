//! Codex provider runtime: drives the official `codex app-server` over
//! newline-delimited JSON-RPC on stdio. Authentication never passes through
//! Synara: the official binary reads its own credentials, so OAuth tokens
//! are never extracted or replayed outside it (Anthropic/OpenAI-style
//! account bans hit ADEs that piggyback on CLI credentials).
//!
//! v1 vertical slice: initialize handshake, thread start/resume, turn start,
//! streaming agentMessage deltas into the projection, terminal
//! turn/completed|aborted|error handling. Server->client approval requests
//! are routed through pending approval interactions outside full-access,
//! while long-lived process parking and collaboration modes remain later slices.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::acp_runner::{
    AssistantTextTracker, append_activity, append_context_window_updated, append_event,
    approval_request_kind_from_type, approval_requested_summary, err,
    next_provider_runtime_sequence, readable_reasoning_detail, redact_sensitive_json_fields,
    requested_mcp_tool_call_presentation, requested_permission_profile, session_set_event,
    set_session, set_turn_state, truncate_activity_detail, turn_start_delivery_mode,
    upsert_reasoning_activity, usage_session_id,
};
use crate::orchestration_engine::{open_state_rw, uuid_v4};
use crate::todo::{WsErr, iso_now_ms};

#[derive(Clone)]
struct TurnTarget {
    stdin: Arc<Mutex<std::process::ChildStdin>>,
    thread_ref: String,
    turn_ref: String,
}

struct RunningTurn {
    target: Option<TurnTarget>,
    cancelled: Arc<AtomicBool>,
}

static RUNNING: LazyLock<Mutex<HashMap<String, RunningTurn>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

// Stop can arrive while Codex is launching, before turn/start returns its id.
// Keep the cancellation flag registered across that entire interval.
struct TurnRegistration {
    thread_id: String,
    cancelled: Arc<AtomicBool>,
}

impl TurnRegistration {
    fn reserve(thread_id: String) -> Result<Self, WsErr> {
        let mut map = RUNNING.lock().map_err(|_| err("running map"))?;
        if map.contains_key(&thread_id) {
            return Err(err("Codex is already running a turn for this thread."));
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        map.insert(
            thread_id.clone(),
            RunningTurn {
                target: None,
                cancelled: cancelled.clone(),
            },
        );
        Ok(Self { thread_id, cancelled })
    }
}

impl Drop for TurnRegistration {
    fn drop(&mut self) {
        if let Ok(mut map) = RUNNING.lock() {
            map.remove(&self.thread_id);
        }
    }
}

/// A live Codex app-server parked after a clean turn. Keeping the process
/// preserves authentication, thread state and MCP server startup cost; it is
/// reused only for the same provider thread and launch-fixed settings.
struct ParkedCodex {
    child: Child,
    rpc: Rpc,
    provider_thread_id: String,
    launch_key: String,
    lifecycle_generation: Option<String>,
}

static PARKED: LazyLock<Mutex<HashMap<String, ParkedCodex>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

const CODEX_DISCOVERY_CACHE_MAX_ENTRIES: usize = 128;

#[derive(Default)]
struct DiscoveryCache {
    values: HashMap<String, Value>,
    recent_keys: VecDeque<String>,
}

impl DiscoveryCache {
    fn get(&mut self, key: &str) -> Option<Value> {
        let value = self.values.get(key).cloned()?;
        if let Some(index) = self.recent_keys.iter().position(|entry| entry == key) {
            self.recent_keys.remove(index);
        }
        self.recent_keys.push_back(key.to_string());
        Some(value)
    }

    fn put(&mut self, key: String, value: Value) {
        self.values.insert(key.clone(), value);
        if let Some(index) = self.recent_keys.iter().position(|entry| entry == &key) {
            self.recent_keys.remove(index);
        }
        self.recent_keys.push_back(key);
        while self.recent_keys.len() > CODEX_DISCOVERY_CACHE_MAX_ENTRIES {
            if let Some(oldest) = self.recent_keys.pop_front() {
                self.values.remove(&oldest);
            }
        }
    }
}

static DISCOVERY_PLUGINS_CACHE: LazyLock<Mutex<DiscoveryCache>> =
    LazyLock::new(|| Mutex::new(DiscoveryCache::default()));
static DISCOVERY_SKILLS_CACHE: LazyLock<Mutex<DiscoveryCache>> =
    LazyLock::new(|| Mutex::new(DiscoveryCache::default()));
static DISCOVERY_PLUGIN_DETAIL_CACHE: LazyLock<Mutex<DiscoveryCache>> =
    LazyLock::new(|| Mutex::new(DiscoveryCache::default()));

fn cached_discovery_reply(mut value: Value) -> Value {
    if let Some(record) = value.as_object_mut() {
        record.insert("cached".to_string(), json!(true));
    }
    value
}

fn discovery_cache_lookup(cache: &LazyLock<Mutex<DiscoveryCache>>, key: &str) -> Option<Value> {
    cache.lock().ok()?.get(key).map(cached_discovery_reply)
}

fn discovery_cache_store(cache: &LazyLock<Mutex<DiscoveryCache>>, key: String, value: &Value) {
    if let Ok(mut cache) = cache.lock() {
        cache.put(key, value.clone());
    }
}

fn discovery_auth_fingerprint(instance_id: Option<&str>) -> String {
    // The cache key must change when the account backing a discovery request
    // changes, but Synara deliberately never opens credential files. Use the
    // effective home selected for the child process and only metadata of its
    // auth/config entries: enough to invalidate on ordinary login/config writes
    // without copying or hashing secret contents.
    let mut environment_home = None;
    let mut environment_userprofile = None;
    let mut environment_codex_home = None;
    let settings = crate::server_settings::current();
    if let Some(instance) =
        crate::provider_instances::resolve_instance(&settings, instance_id, Some("codex"))
    {
        for (key, value) in crate::provider_instances::instance_start_environment(&instance) {
            match key.as_str() {
                "CODEX_HOME" if !value.trim().is_empty() => environment_codex_home = Some(value),
                "HOME" if !value.trim().is_empty() => environment_home = Some(value),
                "USERPROFILE" if !value.trim().is_empty() => environment_userprofile = Some(value),
                _ => {}
            }
        }
    }
    let home = environment_codex_home
        .map(std::path::PathBuf::from)
        .or_else(|| environment_home.map(|home| std::path::PathBuf::from(home).join(".codex")))
        .or_else(|| {
            environment_userprofile.map(|home| std::path::PathBuf::from(home).join(".codex"))
        })
        .or_else(|| {
            std::env::var("CODEX_HOME")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .map(std::path::PathBuf::from)
        })
        .or_else(|| {
            std::env::var("USERPROFILE")
                .ok()
                .map(|user| std::path::PathBuf::from(user).join(".codex"))
        })
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|user| std::path::PathBuf::from(user).join(".codex"))
        });
    let Some(home) = home else {
        return "home-unknown".to_string();
    };
    let mut parts = Vec::new();
    for name in ["auth.json", "config.toml"] {
        let path = home.join(name);
        match std::fs::metadata(&path) {
            Ok(metadata) => {
                let modified = metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|duration| duration.as_millis())
                    .unwrap_or(0);
                parts.push(format!("{}:{}:{}", name, metadata.len(), modified));
            }
            Err(_) => parts.push(format!("{}:missing", name)),
        }
    }
    parts.join("|")
}

const CODEX_DISCOVERY_SESSION_IDLE: std::time::Duration = std::time::Duration::from_secs(15);
const CODEX_APP_SERVER_MAX_DISCOVERY_FRAME_BYTES: u64 = 32 * 1024 * 1024;

struct DiscoveryAppServer {
    child: Child,
    stdin: ChildStdin,
    rx: std::sync::mpsc::Receiver<Value>,
    next_id: i64,
    last_used: std::time::Instant,
}

static DISCOVERY_APP_SERVERS: LazyLock<Mutex<HashMap<String, Arc<Mutex<DiscoveryAppServer>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static DISCOVERY_REAPER: std::sync::Once = std::sync::Once::new();

struct DiscoveryStartup {
    result: Mutex<Option<Result<(), (String, Option<&'static str>)>>>,
    result_ready: Condvar,
}

static DISCOVERY_APP_SERVER_STARTUPS: LazyLock<Mutex<HashMap<String, Arc<DiscoveryStartup>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct DiscoveryStartupOwner {
    key: String,
    startup: Arc<DiscoveryStartup>,
    completed: bool,
}

impl DiscoveryStartupOwner {
    fn complete(&mut self, result: Result<(), (String, Option<&'static str>)>) {
        if self.completed {
            return;
        }
        self.completed = true;
        if let Ok(mut slot) = self.startup.result.lock() {
            *slot = Some(result);
        }
        if let Ok(mut startups) = DISCOVERY_APP_SERVER_STARTUPS.lock() {
            if startups
                .get(&self.key)
                .is_some_and(|current| Arc::ptr_eq(current, &self.startup))
            {
                startups.remove(&self.key);
            }
        }
        self.startup.result_ready.notify_all();
    }
}

impl Drop for DiscoveryStartupOwner {
    fn drop(&mut self) {
        self.complete(Err((
            "codex discovery startup interrupted".to_string(),
            None,
        )));
    }
}

enum DiscoveryStartupClaim {
    Wait(Arc<DiscoveryStartup>),
    Owner(DiscoveryStartupOwner),
}

fn claim_discovery_startup(key: &str) -> Result<DiscoveryStartupClaim, WsErr> {
    let mut startups = DISCOVERY_APP_SERVER_STARTUPS
        .lock()
        .map_err(|_| err("codex discovery startup lock"))?;
    if let Some(startup) = startups.get(key).cloned() {
        return Ok(DiscoveryStartupClaim::Wait(startup));
    }
    let startup = Arc::new(DiscoveryStartup {
        result: Mutex::new(None),
        result_ready: Condvar::new(),
    });
    startups.insert(key.to_string(), startup.clone());
    Ok(DiscoveryStartupClaim::Owner(DiscoveryStartupOwner {
        key: key.to_string(),
        startup,
        completed: false,
    }))
}

fn wait_for_discovery_startup(startup: &Arc<DiscoveryStartup>) -> Result<(), WsErr> {
    let mut result = startup
        .result
        .lock()
        .map_err(|_| err("codex discovery startup lock"))?;
    loop {
        if let Some(result) = result.as_ref() {
            return result.clone().map_err(|(message, context)| WsErr(message, context));
        }
        result = startup
            .result_ready
            .wait(result)
            .map_err(|_| err("codex discovery startup lock"))?;
    }
}

fn spawn_codex_app_server_io(
    cwd: &str,
    instance_id: Option<&str>,
) -> Result<(Child, ChildStdin, std::sync::mpsc::Receiver<Value>), WsErr> {
    let working_cwd = if cwd.trim().is_empty() {
        std::env::current_dir().ok()
    } else {
        Some(std::path::PathBuf::from(cwd))
    };
    let mut command = codex_process_command(instance_id, working_cwd.as_deref())?;
    let child_command = command.arg("app-server");
    if let Some(cwd) = working_cwd.as_deref() {
        child_command.current_dir(cwd);
    }
    let mut child = child_command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| err(format!("could not launch `codex app-server`: {e}")))?;
    let stdin = child.stdin.take().ok_or_else(|| err("codex stdin"))?;
    let stdout = child.stdout.take().ok_or_else(|| err("codex stdout"))?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            let mut line = String::new();
            let Ok(n) = reader
                .by_ref()
                .take(CODEX_APP_SERVER_MAX_DISCOVERY_FRAME_BYTES + 1)
                .read_line(&mut line)
            else {
                break;
            };
            if n == 0 || line.len() as u64 > CODEX_APP_SERVER_MAX_DISCOVERY_FRAME_BYTES {
                break;
            }
            if let Ok(value) = serde_json::from_str::<Value>(
                line.trim_end_matches([char::from(10), char::from(13)]),
            ) {
                let _ = tx.send(value);
            }
        }
    });
    Ok((child, stdin, rx))
}

fn initialize_discovery_app_server(
    stdin: &mut ChildStdin,
    rx: &std::sync::mpsc::Receiver<Value>,
) -> Result<(), WsErr> {
    write_json_line(
        stdin,
        &json!({
            "jsonrpc":"2.0",
            "id":1,
            "method":"initialize",
            "params":{
                "clientInfo":{"name":"synara_desktop","title":"Synara Desktop","version":"0.1.0"},
                "capabilities":{"experimentalApi":true},
            },
        }),
    )?;
    let started = std::time::Instant::now();
    while started.elapsed() < std::time::Duration::from_secs(20) {
        match rx.recv_timeout(std::time::Duration::from_millis(200)) {
            Ok(value) if value.get("id").and_then(Value::as_i64) == Some(1) => {
                if value.get("error").is_some() {
                    return Err(err(format!("codex initialize failed: {value}")));
                }
                write_json_line(stdin, &json!({"jsonrpc":"2.0","method":"initialized"}))?;
                return Ok(());
            }
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(err("codex app-server exited during initialize"));
            }
        }
    }
    Err(err("codex initialize timed out"))
}

fn discovery_app_server_call(
    session: &mut DiscoveryAppServer,
    method: &str,
    params: &Value,
) -> Result<Value, WsErr> {
    let id = session.next_id;
    session.next_id += 1;
    write_json_line(
        &mut session.stdin,
        &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
    )?;
    let started = std::time::Instant::now();
    while started.elapsed() < std::time::Duration::from_secs(20) {
        match session
            .rx
            .recv_timeout(std::time::Duration::from_millis(200))
        {
            Ok(value) if value.get("id").and_then(Value::as_i64) == Some(id) => {
                return Ok(value);
            }
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(err(format!(
                    "codex app-server exited before {method} completed"
                )));
            }
        }
    }
    Err(err(format!("codex {method} timed out")))
}

fn kill_discovery_app_server(session: &Arc<Mutex<DiscoveryAppServer>>) {
    if let Ok(mut session) = session.lock() {
        let _ = session.child.kill();
        let _ = session.child.wait();
    }
}

fn remove_discovery_app_server(key: &str, session: &Arc<Mutex<DiscoveryAppServer>>) {
    let stale = if let Ok(mut sessions) = DISCOVERY_APP_SERVERS.lock() {
        if sessions
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, session))
        {
            sessions.remove(key)
        } else {
            None
        }
    } else {
        None
    };
    if let Some(stale) = stale {
        kill_discovery_app_server(&stale);
    }
}

fn discovery_app_server_usable(session: &Arc<Mutex<DiscoveryAppServer>>) -> bool {
    let Ok(mut session) = session.try_lock() else {
        return true;
    };
    if session.last_used.elapsed() >= CODEX_DISCOVERY_SESSION_IDLE {
        return false;
    }
    matches!(session.child.try_wait(), Ok(None))
}

fn reap_idle_discovery_app_servers() {
    let stale = if let Ok(mut sessions) = DISCOVERY_APP_SERVERS.lock() {
        let keys = sessions
            .iter()
            .filter_map(|(key, session)| {
                let Ok(session) = session.try_lock() else {
                    return None;
                };
                (session.last_used.elapsed() >= CODEX_DISCOVERY_SESSION_IDLE).then(|| key.clone())
            })
            .collect::<Vec<_>>();
        keys.into_iter()
            .filter_map(|key| sessions.remove(&key))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    for session in stale {
        kill_discovery_app_server(&session);
    }
}

fn ensure_discovery_reaper() {
    DISCOVERY_REAPER.call_once(|| {
        std::thread::spawn(|| {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(5));
                reap_idle_discovery_app_servers();
            }
        });
    });
}

fn discovery_session_key(cwd: &str, instance_id: Option<&str>) -> String {
    let cwd = cwd.trim();
    let effective_cwd = if cwd.is_empty() {
        std::env::current_dir()
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_default()
    } else {
        cwd.to_string()
    };
    json!({
        "cwd": effective_cwd,
        "instanceId": instance_id.map(str::trim).filter(|value| !value.is_empty()).unwrap_or("default"),
        "auth": discovery_auth_fingerprint(instance_id),
    })
    .to_string()
}

fn discovery_app_server_session(
    cwd: &str,
    instance_id: Option<&str>,
) -> Result<Arc<Mutex<DiscoveryAppServer>>, WsErr> {
    ensure_discovery_reaper();
    reap_idle_discovery_app_servers();
    let key = discovery_session_key(cwd, instance_id);
    let mut startup_owner = loop {
        if let Some(existing) = DISCOVERY_APP_SERVERS
            .lock()
            .ok()
            .and_then(|sessions| sessions.get(&key).cloned())
        {
            if discovery_app_server_usable(&existing) {
                return Ok(existing);
            }
            remove_discovery_app_server(&key, &existing);
        }

        match claim_discovery_startup(&key)? {
            DiscoveryStartupClaim::Wait(startup) => {
                wait_for_discovery_startup(&startup)?;
            }
            DiscoveryStartupClaim::Owner(owner) => break owner,
        }
    };

    let outcome = (|| {
        let (mut child, mut stdin, rx) = spawn_codex_app_server_io(cwd, instance_id)?;
        if let Err(error) = initialize_discovery_app_server(&mut stdin, &rx) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        let session = Arc::new(Mutex::new(DiscoveryAppServer {
            child,
            stdin,
            rx,
            next_id: 2,
            last_used: std::time::Instant::now(),
        }));
        let replaced = DISCOVERY_APP_SERVERS
            .lock()
            .map_err(|_| err("codex discovery session lock"))?
            .insert(key.clone(), session.clone());
        if let Some(replaced) = replaced {
            kill_discovery_app_server(&replaced);
        }
        Ok(session)
    })();
    match outcome {
        Ok(session) => {
            startup_owner.complete(Ok(()));
            Ok(session)
        }
        Err(error) => {
            startup_owner.complete(Err((error.0.clone(), error.1)));
            Err(error)
        }
    }
}

/// Send one discovery request through the cwd/account-scoped app-server kept
/// warm for upstream's 15s idle window. Cache misses for plugins, skills and
/// plugin details therefore share one official process instead of paying a
/// cold start per method. This is the dedicated-session half of upstream's
/// discovery behavior; reusing an active turn's app-server needs a separate
/// refactor because turn RPC ownership is currently single-consumer.
fn codex_discovery_app_server_request(
    cwd: &str,
    method: &str,
    params: &Value,
    instance_id: Option<&str>,
) -> Result<Value, WsErr> {
    let key = discovery_session_key(cwd, instance_id);
    let session_arc = discovery_app_server_session(cwd, instance_id)?;
    let result = {
        let mut session = session_arc
            .lock()
            .map_err(|_| err("codex discovery session lock"))?;
        session.last_used = std::time::Instant::now();
        let result = discovery_app_server_call(&mut session, method, params);
        session.last_used = std::time::Instant::now();
        result
    };
    let response = match result {
        Ok(response) => response,
        Err(error) => {
            remove_discovery_app_server(&key, &session_arc);
            return Err(error);
        }
    };
    if let Some(error) = response.get("error") {
        return Err(err(format!("codex {method} failed: {error}")));
    }
    Ok(response)
}

fn drop_parked(mut parked: ParkedCodex) {
    let _ = parked.child.kill();
    let _ = parked.child.wait();
}

fn take_parked(thread_id: &str, launch_key: &str) -> Option<ParkedCodex> {
    let parked = PARKED.lock().ok()?.remove(thread_id)?;
    crate::parked_lru::unregister(thread_id);
    if parked.launch_key != launch_key {
        drop_parked(parked);
        return None;
    }
    let mut parked = parked;
    match parked.child.try_wait() {
        Ok(None) => Some(parked),
        _ => {
            drop_parked(parked);
            None
        }
    }
}

pub fn has_running_turn(thread_id: &str) -> bool {
    RUNNING
        .lock()
        .ok()
        .map(|m| m.contains_key(thread_id))
        .unwrap_or(false)
}

/// Inject user text into the live Codex turn. The app-server consumes the
/// input at the model's next turn boundary; its response frame is read and
/// ignored by the runner's notification loop, so this is intentionally a
/// fire-and-forget write like upstream's steer delivery surface.
pub fn drop_thread_resources(thread_id: &str) {
    if let Ok(conn) = open_state_rw() {
        let attachments_dir = crate::provider_attachments::attachments_dir();
        let _ = settle_late_codex_assistants_for_thread(&conn, thread_id, &attachments_dir);
    }
    clear_late_codex_assistants_for_thread(thread_id);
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
    settle_all_late_codex_assistants_for_exit();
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

pub fn steer_turn(thread_id: &str, text: &str) -> bool {
    let (stdin, thread_ref, turn_ref) = match RUNNING.lock() {
        Ok(m) => match m.get(thread_id).and_then(|turn| turn.target.as_ref()) {
            Some(rt) if !rt.turn_ref.is_empty() => {
                (rt.stdin.clone(), rt.thread_ref.clone(), rt.turn_ref.clone())
            }
            _ => return false,
        },
        Err(_) => return false,
    };
    let steer = json!({
        "jsonrpc": "2.0",
        "id": -2,
        "method": "turn/steer",
        "params": {
            "threadId": thread_ref,
            "input": [{"type": "text", "text": text, "text_elements": []}],
            "expectedTurnId": turn_ref,
        },
    });
    if let Ok(mut s) = stdin.lock() {
        return s
            .write_all(steer.to_string().as_bytes())
            .and_then(|_| s.write_all(b"\n"))
            .and_then(|_| s.flush())
            .is_ok();
    }
    false
}

/// Interrupt the live turn through the app-server's own `turn/interrupt`
/// request; the process itself stays owned by the runner thread.
pub fn cancel_turn(thread_id: &str) {
    let target = RUNNING.lock().ok().and_then(|map| {
        let turn = map.get(thread_id)?;
        turn.cancelled.store(true, Ordering::SeqCst);
        turn.target.clone()
    });
    let Some(TurnTarget { stdin, thread_ref, turn_ref }) = target else {
        return;
    };
    if turn_ref.is_empty() {
        return;
    }
    let cancel = json!({
        "jsonrpc": "2.0",
        "id": -1,
        "method": "turn/interrupt",
        "params": {"threadId": thread_ref, "turnId": turn_ref},
    });
    if let Ok(mut s) = stdin.lock() {
        let _ = s.write_all(cancel.to_string().as_bytes());
        let _ = s.write_all(b"\n");
        let _ = s.flush();
    }
}

pub(crate) fn codex_binary() -> String {
    for key in ["SYNARA_CODEX_CLI", "CODEX_BINARY_PATH"] {
        if let Ok(p) = std::env::var(key) {
            if !p.trim().is_empty() {
                return p;
            }
        }
    }
    "codex".to_string()
}

fn codex_binary_for_instance(instance_id: Option<&str>) -> String {
    crate::acp_runner::provider_instance_binary_path("codex", instance_id)
        .unwrap_or_else(codex_binary)
}

fn codex_process_home_dir() -> String {
    for key in ["HOME", "USERPROFILE"] {
        if let Ok(value) = std::env::var(key)
            && !value.trim().is_empty()
        {
            return value;
        }
    }
    String::new()
}

pub(crate) fn codex_process_command(
    instance_id: Option<&str>,
    cwd: Option<&std::path::Path>,
) -> Result<Command, WsErr> {
    let settings = crate::server_settings::current();
    if let Some(instance) =
        crate::provider_instances::resolve_instance(&settings, instance_id, Some("codex"))
    {
        let config_has_explicit_home = ["homePath", "shadowHomePath", "profileDir"]
            .iter()
            .any(|key| {
                instance
                    .config
                    .get(*key)
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.trim().is_empty())
            });
        if config_has_explicit_home {
            let environment =
                crate::provider_instances::instance_child_environment("codex", instance_id);
            let options = crate::usage_limit_binding::codex_provider_start_options(&instance);
            let home_dir = codex_process_home_dir();
            let platform = crate::usage_limit_binding::current_platform();
            let continuation =
                crate::usage_limit_binding::codex_continuation_input_from_options(
                    platform,
                    &environment,
                    &home_dir,
                    options.as_ref(),
                    None,
                );
            let request = crate::usage_limit_binding::CodexOverlayRequest {
                platform,
                env: &continuation.env,
                home_dir: &home_dir,
                home_path: continuation.home_path.as_deref(),
                shadow_home_path: continuation.shadow_home_path.as_deref(),
                account_id: continuation.account_id.as_deref(),
                append_config_toml: None,
                codex_import_home: None,
                expected_shared_continuation_generation: None,
                allow_legacy_shared_continuation_migration: false,
                explicit_codex_home: continuation.explicit_codex_home,
                explicit_codex_sqlite_home: continuation.explicit_codex_sqlite_home,
            };
            let effective =
                crate::usage_limit_binding::build_codex_process_env_with_overlay(&request, false)
                    .map_err(|error| {
                        err(format!(
                            "could not prepare Codex account home overlay: {error}"
                        ))
                    })?;
            return Ok(crate::acp_runner::provider_process_command_in_environment(
                &codex_binary_for_instance(instance_id),
                &effective,
                cwd,
            ));
        }
    }
    let environment = crate::provider_instances::instance_child_environment("codex", instance_id);
    Ok(crate::acp_runner::provider_process_command_in_environment(
        &codex_binary_for_instance(instance_id),
        &environment,
        cwd,
    ))
}

/// Runtime mode -> turn/thread overrides, mirroring upstream's mapping for
/// the modes this slice supports.
fn runtime_overrides(runtime_mode: &str) -> Value {
    match runtime_mode {
        "approval-required" | "plan" | "auto" => json!({
            "approvalPolicy": "on-request",
            "approvalsReviewer": "user",
            "sandbox": "workspace-write",
        }),
        _ => json!({
            "approvalPolicy": "never",
            "approvalsReviewer": "user",
            "sandbox": "danger-full-access",
        }),
    }
}

const CODEX_TOOL_LIFECYCLE_ITEM_TYPES: &[&str] = &[
    "command_execution",
    "file_change",
    "mcp_tool_call",
    "dynamic_tool_call",
    "collab_agent_tool_call",
    "web_search",
    "image_view",
    "image_generation",
];

fn codex_normalize_item_type(raw: &str) -> String {
    let mut normalized = String::with_capacity(raw.len() + 8);
    let mut previous: Option<char> = None;
    for ch in raw.trim().chars() {
        if matches!(ch, '.' | '_' | '/' | '-') || ch.is_whitespace() {
            if !normalized.is_empty() && !normalized.ends_with(' ') {
                normalized.push(' ');
            }
            previous = Some(' ');
            continue;
        }
        if ch.is_uppercase()
            && previous.is_some_and(|prev| prev.is_ascii_lowercase() || prev.is_ascii_digit())
        {
            normalized.push(' ');
        }
        normalized.push(ch.to_ascii_lowercase());
        previous = Some(ch);
    }
    normalized.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn codex_is_generated_image_item_type(raw: &str) -> bool {
    let compact = raw
        .trim()
        .chars()
        .filter(|ch| !matches!(ch, '.' | '_' | '/' | '-') && !ch.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    matches!(
        compact.as_str(),
        "imagegeneration" | "imagegenerationcall" | "imagegenerationend"
    )
}

fn codex_canonical_item_type(raw: &str) -> &'static str {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "unknown";
    }
    if codex_is_generated_image_item_type(trimmed) {
        return "image_generation";
    }
    let normalized = codex_normalize_item_type(trimmed);
    if normalized == "sub agent activity" {
        return "collab_agent_tool_call";
    }
    if normalized.contains("user") {
        return "user_message";
    }
    if normalized.contains("agent message") || normalized.contains("assistant") {
        return "assistant_message";
    }
    if normalized.contains("reasoning") || normalized.contains("thought") {
        return "reasoning";
    }
    if normalized.contains("plan") || normalized.contains("todo") {
        return "plan";
    }
    if normalized.contains("command") {
        return "command_execution";
    }
    if normalized.contains("file change") || normalized.contains("patch") || normalized.contains("edit") {
        return "file_change";
    }
    if normalized.contains("mcp") {
        return "mcp_tool_call";
    }
    if normalized.contains("dynamic tool") {
        return "dynamic_tool_call";
    }
    if normalized.contains("collab") || normalized.contains("sub agent") {
        return "collab_agent_tool_call";
    }
    if normalized.contains("web search") {
        return "web_search";
    }
    if normalized.contains("image") {
        return "image_view";
    }
    if normalized.contains("review entered") || normalized.contains("entered review") {
        return "review_entered";
    }
    if normalized.contains("review exited") || normalized.contains("exited review") {
        return "review_exited";
    }
    if normalized.contains("compact") {
        return "context_compaction";
    }
    if normalized.contains("error") {
        return "error";
    }
    "unknown"
}

fn codex_is_tool_lifecycle_item_type(item_type: &str) -> bool {
    CODEX_TOOL_LIFECYCLE_ITEM_TYPES.contains(&item_type)
}

fn codex_item_source(params: &Value) -> &Value {
    params
        .get("item")
        .filter(|value| value.is_object())
        .unwrap_or(params)
}

fn codex_item_type_from_params(params: &Value) -> Option<&str> {
    let source = codex_item_source(params);
    source
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| source.get("kind").and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn codex_is_row_making_event(method: &str, params: &Value) -> bool {
    match method {
        "item/started" | "item/updated" | "item/completed" => {
            let Some(raw_type) = codex_item_type_from_params(params) else {
                return false;
            };
            let canonical = codex_canonical_item_type(raw_type);
            codex_is_tool_lifecycle_item_type(canonical) || canonical == "context_compaction"
        }
        "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => true,
        "item/tool/requestUserInput/answered" => true,
        "error" => params
            .get("willRetry")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        _ => false,
    }
}

fn codex_joined_content_text(value: &Value) -> Option<String> {
    let items = value.as_array()?;
    let mut parts = Vec::new();
    for entry in items {
        let text = match entry {
            Value::String(text) => Some(text.as_str()),
            Value::Object(map) => map
                .get("text")
                .and_then(Value::as_str)
                .or_else(|| map.get("summary").and_then(Value::as_str)),
            _ => None,
        };
        if let Some(text) = text {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed.to_string());
            }
        }
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

fn codex_assistant_completion_text(params: &Value) -> Option<String> {
    let source = codex_item_source(params);
    for key in ["content", "text", "summary"] {
        let Some(value) = source.get(key) else {
            continue;
        };
        let candidate = match value {
            Value::String(text) => {
                let trimmed = text.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }
            Value::Array(_) => codex_joined_content_text(value),
            Value::Object(map) => map
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string),
            _ => None,
        };
        if let Some(candidate) = candidate {
            return Some(candidate);
        }
    }
    params
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn codex_accumulate_completion_text(accumulator: &mut Option<String>, text: Option<String>) {
    let Some(text) = text.filter(|value| !value.trim().is_empty()) else {
        return;
    };
    match accumulator {
        Some(existing) if existing == &text => {}
        Some(existing) => existing.push_str(&text),
        None => *accumulator = Some(text),
    }
}

fn codex_assistant_message_has_text(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
) -> Result<bool, WsErr> {
    conn.query_row(
        "SELECT text FROM projection_thread_messages \
         WHERE thread_id = ?1 AND message_id = ?2",
        params![thread_id, message_id],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map(|text| text.is_some_and(|value| !value.is_empty()))
    .map_err(|e| err(format!("assistant message lookup: {e}")))
}

fn codex_json_number(value: f64) -> Value {
    if value.fract() == 0.0 && value >= i64::MIN as f64 && value <= i64::MAX as f64 {
        json!(value as i64)
    } else {
        serde_json::Number::from_f64(value)
            .map(Value::Number)
            .unwrap_or(Value::Null)
    }
}

/// Upstream `normalizeCodexTokenUsage`: unwrap the app-server totals/last
/// snapshot, prefer the latest request's tokens for the context-window meter,
/// and keep the cumulative usage only when both input and output are known.
fn normalize_codex_token_usage(value: &Value) -> Option<Value> {
    let usage = value.as_object()?;
    let total_usage = usage
        .get("total_token_usage")
        .or_else(|| usage.get("total"))
        .and_then(Value::as_object);
    let last_usage = usage
        .get("last_token_usage")
        .or_else(|| usage.get("last"))
        .and_then(Value::as_object);
    let number = |object: Option<&serde_json::Map<String, Value>>, keys: &[&str]| -> Option<f64> {
        let object = object?;
        keys.iter().find_map(|key| {
            object
                .get(*key)
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite())
        })
    };
    let total_processed_tokens = number(total_usage, &["total_tokens", "totalTokens"]);
    let used_tokens = number(last_usage, &["total_tokens", "totalTokens"])
        .or(total_processed_tokens)
        .filter(|value| *value > 0.0)?;
    let max_tokens = number(Some(usage), &["model_context_window", "modelContextWindow"]);
    let input_tokens = number(last_usage, &["input_tokens", "inputTokens"]);
    let cached_input_tokens = number(last_usage, &["cached_input_tokens", "cachedInputTokens"]);
    let output_tokens = number(last_usage, &["output_tokens", "outputTokens"]);
    let reasoning_output_tokens =
        number(last_usage, &["reasoning_output_tokens", "reasoningOutputTokens"]);
    let total_input = number(total_usage, &["input_tokens", "inputTokens"]);
    let total_output = number(total_usage, &["output_tokens", "outputTokens"]);
    let total_cached = number(total_usage, &["cached_input_tokens", "cachedInputTokens"]);
    let total_writes = number(
        total_usage,
        &["cacheWriteInputTokens", "cache_write_input_tokens"],
    );

    let mut out = serde_json::Map::new();
    out.insert("usedTokens".to_string(), codex_json_number(used_tokens));
    if let (Some(total_input), Some(total_output)) = (total_input, total_output) {
        let mut cumulative = serde_json::Map::new();
        cumulative.insert("inputTokens".to_string(), codex_json_number(total_input));
        cumulative.insert("outputTokens".to_string(), codex_json_number(total_output));
        if let Some(total_cached) = total_cached {
            cumulative.insert(
                "cachedInputTokens".to_string(),
                codex_json_number(total_cached),
            );
        }
        if let Some(total_writes) = total_writes {
            cumulative.insert(
                "cacheCreationInputTokens".to_string(),
                codex_json_number(total_writes),
            );
        }
        out.insert("cumulativeUsage".to_string(), Value::Object(cumulative));
    }
    if let Some(total_processed_tokens) =
        total_processed_tokens.filter(|value| *value > used_tokens)
    {
        out.insert(
            "totalProcessedTokens".to_string(),
            codex_json_number(total_processed_tokens),
        );
    }
    if let Some(value) = max_tokens {
        out.insert("maxTokens".to_string(), codex_json_number(value));
    }
    if let Some(value) = input_tokens {
        out.insert("inputTokens".to_string(), codex_json_number(value));
    }
    if let Some(value) = cached_input_tokens {
        out.insert("cachedInputTokens".to_string(), codex_json_number(value));
    }
    if let Some(value) = output_tokens {
        out.insert("outputTokens".to_string(), codex_json_number(value));
    }
    if let Some(value) = reasoning_output_tokens {
        out.insert(
            "reasoningOutputTokens".to_string(),
            codex_json_number(value),
        );
    }
    out.insert(
        "lastUsedTokens".to_string(),
        codex_json_number(used_tokens),
    );
    if let Some(value) = input_tokens {
        out.insert("lastInputTokens".to_string(), codex_json_number(value));
    }
    if let Some(value) = cached_input_tokens {
        out.insert(
            "lastCachedInputTokens".to_string(),
            codex_json_number(value),
        );
    }
    if let Some(value) = output_tokens {
        out.insert("lastOutputTokens".to_string(), codex_json_number(value));
    }
    if let Some(value) = reasoning_output_tokens {
        out.insert(
            "lastReasoningOutputTokens".to_string(),
            codex_json_number(value),
        );
    }
    out.insert("compactsAutomatically".to_string(), json!(true));
    Some(Value::Object(out))
}

fn apply_codex_live_token_usage(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
    provider_thread_id: &str,
    params: &Value,
) -> Result<bool, WsErr> {
    let source = params
        .get("tokenUsage")
        .filter(|value| value.is_object())
        .unwrap_or(params);
    let Some(usage) = normalize_codex_token_usage(source) else {
        return Ok(false);
    };
    let usage_session = usage_session_id(
        "codex",
        (!provider_thread_id.is_empty()).then_some(provider_thread_id),
        None,
    );
    let _activity_changed = append_context_window_updated(
        conn,
        thread_id,
        turn_id,
        "codex",
        &usage,
        usage_session.as_deref(),
    )?;
    let payload = json!({
        "threadId": thread_id,
        "turnId": turn_id,
        "usage": usage,
        "raw": {
            "source": "codex.app-server.notification",
            "method": "thread/tokenUsage/updated",
            "payload": params,
        },
    });
    if let Err(error) = append_event(
        conn,
        thread_id,
        "thread.token-usage.updated",
        &iso_now_ms(),
        payload,
    ) {
        eprintln!("codex_runner: usage event failed: {}", error.0);
    }
    Ok(true)
}

fn apply_codex_assistant_runtime_event(
    conn: &Connection,
    tracker: &AssistantTextTracker,
    completion_text: &mut Option<String>,
    method: &str,
    params: &Value,
    runtime_sequence: i64,
    child_owned: bool,
) {
    if child_owned {
        return;
    }
    if codex_is_row_making_event(method, params) {
        tracker.flush_as_row_boundary_with_conn(conn);
    }
    match method {
        "item/agentMessage/delta" => {
            let delta = params
                .get("delta")
                .and_then(Value::as_str)
                .or_else(|| params.get("text").and_then(Value::as_str));
            if let Some(delta) = delta {
                tracker.push_chunk(delta, &iso_now_ms(), runtime_sequence);
            }
        }
        "item/completed" => {
            let item_type = codex_item_type_from_params(params)
                .map(codex_canonical_item_type)
                .unwrap_or("unknown");
            if matches!(item_type, "assistant_message" | "review_exited") {
                codex_accumulate_completion_text(
                    completion_text,
                    codex_assistant_completion_text(params),
                );
            }
        }
        _ => {}
    }
}

fn finish_codex_assistant_message(
    conn: &Connection,
    tracker: &AssistantTextTracker,
    completion_text: Option<&str>,
    thread_id: &str,
    message_id: &str,
    attachments_dir: &std::path::Path,
) -> Result<bool, WsErr> {
    let fallback_text = if codex_assistant_message_has_text(conn, thread_id, message_id)? {
        None
    } else {
        completion_text
    };
    tracker.finish_with_conn_and_fallback(conn, attachments_dir, fallback_text)
}

const CODEX_REASONING_SUMMARY_CHAR_CAP: usize = 8_000;
const CODEX_REASONING_SUMMARY_PART_CAP: usize = 24;

fn codex_event_item_id(params: &Value) -> Option<String> {
    let nonempty = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    for key in ["itemId", "item_id"] {
        if let Some(id) = nonempty(params.get(key)) {
            return Some(id);
        }
        if let Some(id) = nonempty(params.get("msg").and_then(|msg| msg.get(key))) {
            return Some(id);
        }
    }
    if let Some(item) = params.get("item").filter(|value| value.is_object()) {
        for key in ["id", "itemId", "item_id", "callId", "call_id"] {
            if let Some(id) = nonempty(item.get(key)) {
                return Some(id);
            }
        }
    }
    if let Some(msg) = params.get("msg") {
        for key in ["id", "callId", "call_id"] {
            if let Some(id) = nonempty(msg.get(key)) {
                return Some(id);
            }
        }
    }
    None
}

fn codex_reasoning_summary_delta(params: &Value) -> Option<(String, i64, String)> {
    let delta = params
        .get("delta")
        .and_then(Value::as_str)
        .or_else(|| params.get("text").and_then(Value::as_str))
        .or_else(|| params.pointer("/content/text").and_then(Value::as_str))
        .or_else(|| {
            params
                .get("msg")
                .and_then(|msg| msg.get("delta"))
                .and_then(Value::as_str)
        })
        .filter(|value| !value.is_empty())?;
    let item_id = codex_event_item_id(params)?;
    let summary_index = params
        .get("summaryIndex")
        .or_else(|| params.get("summary_index"))
        .or_else(|| {
            params.get("msg").and_then(|msg| {
                msg.get("summary_index")
                    .or_else(|| msg.get("summaryIndex"))
            })
        })
        .and_then(Value::as_i64)
        .unwrap_or(0);
    Some((item_id, summary_index, delta.to_string()))
}

fn codex_reasoning_item_detail(params: &Value) -> Option<String> {
    let source = codex_item_source(params);
    match source.get("summary") {
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Some(Value::Array(_)) => {
            codex_joined_content_text(source.get("summary").unwrap_or(&Value::Null))
        }
        _ => None,
    }
}

fn codex_reasoning_completion_status(params: &Value) -> &'static str {
    let status = codex_item_source(params)
        .get("status")
        .and_then(Value::as_str);
    if matches!(status, Some("failed" | "declined")) {
        "failed"
    } else {
        "completed"
    }
}

struct CodexReasoningTracker {
    thread_id: String,
    turn_id: String,
    buffered_summary: Mutex<HashMap<String, BTreeMap<i64, String>>>,
}

fn joined_codex_summary(parts: &BTreeMap<i64, String>) -> Option<String> {
    let joined = parts
        .values()
        .map(|text| text.trim())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    readable_reasoning_detail(&joined)
}

impl CodexReasoningTracker {
    fn new(thread_id: &str, turn_id: &str) -> Self {
        Self {
            thread_id: thread_id.to_string(),
            turn_id: turn_id.to_string(),
            buffered_summary: Mutex::new(HashMap::new()),
        }
    }

    fn push_summary_delta(&self, item_id: &str, summary_index: i64, delta: &str) {
        if summary_index < 0
            || summary_index as usize >= CODEX_REASONING_SUMMARY_PART_CAP
            || delta.is_empty()
        {
            return;
        }
        let Ok(mut map) = self.buffered_summary.lock() else {
            return;
        };
        let parts = map.entry(item_id.to_string()).or_default();
        let other_chars: usize = parts
            .iter()
            .filter(|(index, _)| **index != summary_index)
            .map(|(_, text)| text.chars().count())
            .sum();
        let part_limit = CODEX_REASONING_SUMMARY_CHAR_CAP.saturating_sub(other_chars);
        if part_limit == 0 {
            return;
        }
        let existing = parts.get(&summary_index).cloned().unwrap_or_default();
        let used = existing.chars().count();
        if used >= part_limit {
            return;
        }
        let remaining = part_limit - used;
        let mut next = existing;
        next.extend(delta.chars().take(remaining));
        parts.insert(summary_index, next);
    }

    fn take_buffered_summary(&self, item_id: &str) -> Option<String> {
        let mut map = self.buffered_summary.lock().ok()?;
        let parts = map.remove(item_id)?;
        joined_codex_summary(&parts)
    }

    fn upsert_item(
        &self,
        conn: &Connection,
        item_id: &str,
        detail: &str,
        status: &str,
    ) -> Result<bool, WsErr> {
        upsert_reasoning_activity(
            conn,
            &self.thread_id,
            &self.turn_id,
            item_id,
            detail,
            status,
        )
    }

    fn settle_buffers(&self, conn: &Connection, status: &str) -> Result<bool, WsErr> {
        let drained: Vec<(String, Option<String>)> = {
            let Ok(mut map) = self.buffered_summary.lock() else {
                return Ok(false);
            };
            let keys: Vec<String> = map.keys().cloned().collect();
            keys.into_iter()
                .filter_map(|key| map.remove(&key).map(|parts| (key, joined_codex_summary(&parts))))
                .collect()
        };
        let mut wrote = false;
        for (item_id, detail) in drained {
            if let Some(detail) = detail
                && self.upsert_item(conn, &item_id, &detail, status)?
            {
                wrote = true;
            }
        }
        Ok(wrote)
    }
}

fn apply_codex_reasoning_runtime_event(
    conn: &Connection,
    reasoning: &CodexReasoningTracker,
    method: &str,
    params: &Value,
) -> Result<bool, WsErr> {
    match method {
        "item/reasoning/summaryTextDelta" => {
            let Some((item_id, summary_index, delta)) = codex_reasoning_summary_delta(params)
            else {
                return Ok(false);
            };
            reasoning.push_summary_delta(&item_id, summary_index, &delta);
            Ok(true)
        }
        "item/completed" => {
            let item_type = codex_item_type_from_params(params)
                .map(codex_canonical_item_type)
                .unwrap_or("unknown");
            if item_type != "reasoning" {
                return Ok(false);
            }
            let Some(item_id) = codex_event_item_id(params) else {
                return Ok(false);
            };
            let buffered = reasoning.take_buffered_summary(&item_id);
            let detail = codex_reasoning_item_detail(params)
                .and_then(|value| readable_reasoning_detail(&value))
                .or(buffered);
            let Some(detail) = detail else {
                return Ok(false);
            };
            let status = codex_reasoning_completion_status(params);
            reasoning.upsert_item(conn, &item_id, &detail, status)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

struct LateCodexAssistant {
    provider_turn_id: String,
    provider_thread_id: String,
    tracker: Arc<AssistantTextTracker>,
    completion_text: Option<String>,
    reasoning: Arc<CodexReasoningTracker>,
    terminal_status: String,
}

/// Finalized Codex turns that can still receive late runtime events. Buffered
/// late text is held here until a late item completion claims it or the next
/// turn lifecycle boundary / exit settles it.
static LATE_CODEX_ASSISTANTS: LazyLock<Mutex<HashMap<String, LateCodexAssistant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn codex_event_turn_id(params: &Value) -> Option<String> {
    for key in ["turnId", "turn_id"] {
        if let Some(value) = params
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            return Some(value.to_string());
        }
    }
    if let Some(msg) = params.get("msg") {
        for key in ["turnId", "turn_id"] {
            if let Some(value) = msg
                .get(key)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn codex_turn_diff_text(params: &Value) -> String {
    params
        .get("unifiedDiff")
        .and_then(Value::as_str)
        .or_else(|| params.get("diff").and_then(Value::as_str))
        .or_else(|| params.get("patch").and_then(Value::as_str))
        .unwrap_or("")
        .to_string()
}

pub(crate) fn codex_turn_diff_runtime_event(
    event_id: &str,
    thread_id: &str,
    turn_id: &str,
    provider_thread_id: &str,
    provider_turn_id: &str,
    created_at: &str,
    unified_diff: &str,
) -> Value {
    let mut event = json!({
        "eventId": event_id,
        "provider": "codex",
        "threadId": thread_id,
        "createdAt": created_at,
        "turnId": turn_id,
        "type": "turn.diff.updated",
        "payload": {
            "unifiedDiff": unified_diff,
        },
        "raw": {
            "source": "codex.app-server.notification",
            "method": "turn/diff/updated",
            "payload": {
                "unifiedDiffBytes": unified_diff.len(),
            },
        },
    });
    let mut provider_refs = serde_json::Map::new();
    if !provider_thread_id.is_empty() {
        provider_refs.insert(
            "providerThreadId".to_string(),
            json!(provider_thread_id),
        );
    }
    if !provider_turn_id.is_empty() {
        provider_refs.insert("providerTurnId".to_string(), json!(provider_turn_id));
    }
    if !provider_refs.is_empty()
        && let Some(object) = event.as_object_mut()
    {
        object.insert("providerRefs".to_string(), Value::Object(provider_refs));
    }
    event
}

/// Ordering scope for the Codex runtime journal: one provider turn. Ordinals
/// only have to be stable within a turn, and a provider turn is the unit that
/// survives the active -> late notification handoff.
fn codex_runtime_event_scope(thread_id: &str, provider_turn_id: &str, turn_id: &str) -> String {
    let turn_key = if provider_turn_id.is_empty() {
        turn_id
    } else {
        provider_turn_id
    };
    format!("{thread_id}:{turn_key}")
}

/// Arrival ordinals per Codex turn. Codex notifications carry no native id, so
/// the journal identity is the turn scope plus the ordinal the runner observed
/// that notification at. Replaying the same provider stream therefore reuses
/// the same ids, which makes the durable append idempotent instead of
/// duplicating rows with fresh random ids.
static CODEX_RUNTIME_EVENT_ORDINALS: LazyLock<Mutex<HashMap<String, u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn next_codex_runtime_event_ordinal(scope: &str) -> u64 {
    let mut ordinals = match CODEX_RUNTIME_EVENT_ORDINALS.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let next = ordinals.entry(scope.to_string()).or_insert(0);
    let ordinal = *next;
    *next += 1;
    ordinal
}

fn codex_runtime_event_id(scope: &str, ordinal: u64) -> String {
    format!("codex-rt:{scope}:{ordinal}")
}

fn clear_codex_runtime_event_ordinals(thread_id: &str) {
    if let Ok(mut ordinals) = CODEX_RUNTIME_EVENT_ORDINALS.lock() {
        let prefix = format!("{thread_id}:");
        ordinals.retain(|scope, _| !scope.starts_with(prefix.as_str()));
    }
}

/// Canonical durable envelope for one Codex runtime notification. Field naming
/// follows the upstream `ProviderRuntimeEvent` contract (eventId, provider,
/// threadId, turnId, type, payload, raw, providerRefs) so the journal is
/// readable by the same diagnostics consumers as `turn.diff.updated`.
#[allow(clippy::too_many_arguments)]
fn codex_runtime_event_envelope(
    event_id: &str,
    thread_id: &str,
    turn_id: &str,
    provider_thread_id: &str,
    provider_turn_id: &str,
    method: &str,
    params: &Value,
    created_at: &str,
) -> Value {
    let mut event = json!({
        "eventId": event_id,
        "provider": "codex",
        "threadId": thread_id,
        "createdAt": created_at,
        "type": method,
        "payload": params,
        "raw": {
            "source": "codex.app-server.notification",
            "method": method,
        },
    });
    if !turn_id.is_empty() {
        event["turnId"] = json!(turn_id);
    }
    if let Some(item_id) = params
        .pointer("/item/id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        event["itemId"] = json!(item_id);
    }
    if let Some(request_id) = params
        .get("requestId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        event["requestId"] = json!(request_id);
    }
    let mut provider_refs = serde_json::Map::new();
    if !provider_thread_id.is_empty() {
        provider_refs.insert(
            "providerThreadId".to_string(),
            json!(provider_thread_id),
        );
    }
    if !provider_turn_id.is_empty() {
        provider_refs.insert("providerTurnId".to_string(), json!(provider_turn_id));
    }
    if !provider_refs.is_empty() {
        event["providerRefs"] = Value::Object(provider_refs);
    }
    event
}

/// Append one Codex runtime notification through the single ordered durable
/// path. Callers must supply the connection the turn is already using: the
/// insert order on that connection is the journal order. `created_at` is
/// supplied by the caller so a retried notification keeps byte-identical
/// content and the duplicate-id append stays a no-op instead of a conflict.
#[allow(clippy::too_many_arguments)]
fn persist_codex_runtime_event_with_identity(
    conn: &Connection,
    event_id: &str,
    thread_id: &str,
    turn_id: &str,
    provider_thread_id: &str,
    provider_turn_id: &str,
    method: &str,
    params: &Value,
    created_at: &str,
) -> Result<i64, WsErr> {
    let event = codex_runtime_event_envelope(
        event_id,
        thread_id,
        turn_id,
        provider_thread_id,
        provider_turn_id,
        method,
        params,
        created_at,
    );
    crate::orchestration_engine::append_provider_runtime_event_ordered(
        conn,
        event_id,
        thread_id,
        (!turn_id.is_empty()).then_some(turn_id),
        method,
        event,
    )
}

/// Persist a Codex notification under its stable per-turn identity and return
/// that id (used by the checkpoint placeholder reference).
#[allow(clippy::too_many_arguments)]
fn persist_codex_runtime_event(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
    provider_thread_id: &str,
    provider_turn_id: &str,
    method: &str,
    params: &Value,
) -> Result<String, WsErr> {
    let scope = codex_runtime_event_scope(thread_id, provider_turn_id, turn_id);
    let event_id = codex_runtime_event_id(&scope, next_codex_runtime_event_ordinal(&scope));
    persist_codex_runtime_event_with_identity(
        conn,
        &event_id,
        thread_id,
        turn_id,
        provider_thread_id,
        provider_turn_id,
        method,
        params,
        &iso_now_ms(),
    )?;
    Ok(event_id)
}

pub(crate) fn ingest_codex_turn_diff_notification(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
    provider_thread_id: &str,
    provider_turn_id: &str,
    params: &Value,
    root: Option<&std::path::Path>,
) -> Result<(), WsErr> {
    let scope = codex_runtime_event_scope(thread_id, provider_turn_id, turn_id);
    let event_id = codex_runtime_event_id(&scope, next_codex_runtime_event_ordinal(&scope));
    let unified_diff = codex_turn_diff_text(params);
    let event = codex_turn_diff_runtime_event(
        &event_id,
        thread_id,
        turn_id,
        provider_thread_id,
        provider_turn_id,
        &iso_now_ms(),
        &unified_diff,
    );
    crate::orchestration_engine::append_provider_runtime_event_ordered(
        conn,
        &event_id,
        thread_id,
        (!turn_id.is_empty()).then_some(turn_id),
        "turn.diff.updated",
        event,
    )?;
    if root.is_some_and(|path| !crate::checkpointing::is_git_repo(path)) {
        return Ok(());
    }
    crate::checkpointing::project_provider_diff_placeholder(
        conn,
        thread_id,
        turn_id,
        &event_id,
        &unified_diff,
    )?;
    Ok(())
}

fn register_late_codex_assistant(
    thread_id: &str,
    provider_turn_id: &str,
    provider_thread_id: &str,
    tracker: Arc<AssistantTextTracker>,
    completion_text: Option<String>,
    reasoning: Arc<CodexReasoningTracker>,
    terminal_status: &str,
) {
    if let Ok(mut map) = LATE_CODEX_ASSISTANTS.lock() {
        map.insert(
            thread_id.to_string(),
            LateCodexAssistant {
                provider_turn_id: provider_turn_id.to_string(),
                provider_thread_id: provider_thread_id.to_string(),
                tracker,
                completion_text,
                reasoning,
                terminal_status: terminal_status.to_string(),
            },
        );
    }
}

fn clear_late_codex_assistants_for_thread(thread_id: &str) {
    if let Ok(mut map) = LATE_CODEX_ASSISTANTS.lock() {
        map.remove(thread_id);
    }
    clear_codex_runtime_event_ordinals(thread_id);
}

fn settle_late_codex_assistants_for_thread(
    conn: &Connection,
    thread_id: &str,
    attachments_dir: &std::path::Path,
) -> Result<bool, WsErr> {
    let entry = LATE_CODEX_ASSISTANTS.lock().ok().and_then(|map| {
        map.get(thread_id).map(|entry| {
            (
                entry.tracker.clone(),
                entry.completion_text.clone(),
                entry.reasoning.clone(),
                entry.terminal_status.clone(),
            )
        })
    });
    let Some((tracker, completion_text, reasoning, terminal_status)) = entry else {
        return Ok(false);
    };
    let fallback_text = if codex_assistant_message_has_text(conn, thread_id, tracker.message_id())?
    {
        None
    } else {
        completion_text
    };
    let settled_assistant =
        tracker.finish_with_conn_and_fallback(conn, attachments_dir, fallback_text.as_deref())?;
    let settled_reasoning = reasoning.settle_buffers(conn, &terminal_status)?;
    Ok(settled_assistant || settled_reasoning)
}

fn settle_all_late_codex_assistants_for_exit() {
    let threads: Vec<String> = LATE_CODEX_ASSISTANTS
        .lock()
        .ok()
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default();
    if !threads.is_empty() {
        if let Ok(conn) = open_state_rw() {
            let attachments_dir = crate::provider_attachments::attachments_dir();
            for thread_id in &threads {
                if let Err(e) =
                    settle_late_codex_assistants_for_thread(&conn, thread_id, &attachments_dir)
                {
                    eprintln!(
                        "codex_runner: late assistant settle failed for {thread_id}: {}",
                        e.0
                    );
                }
            }
        }
    }
    if let Ok(mut map) = LATE_CODEX_ASSISTANTS.lock() {
        map.clear();
    }
}

fn try_apply_codex_late_runtime_event(
    conn: &Connection,
    thread_id: &str,
    method: &str,
    params: &Value,
    runtime_sequence: i64,
) -> Result<bool, WsErr> {
    if method.is_empty() {
        return Ok(false);
    }
    let interesting = method == "item/agentMessage/delta"
        || method == "item/completed"
        || method == "item/reasoning/summaryTextDelta"
        || method == "item/reasoning/textDelta"
        || method == "thread/tokenUsage/updated"
        || codex_is_row_making_event(method, params);
    if !interesting {
        return Ok(false);
    }
    let entry = LATE_CODEX_ASSISTANTS.lock().ok().and_then(|map| {
        map.get(thread_id).map(|entry| {
            (
                entry.provider_turn_id.clone(),
                entry.provider_thread_id.clone(),
                entry.tracker.clone(),
                entry.completion_text.clone(),
                entry.reasoning.clone(),
            )
        })
    });
    let Some((provider_turn_id, provider_thread_id, tracker, mut completion_text, reasoning)) =
        entry
    else {
        return Ok(false);
    };
    if let Some(turn_id) = codex_event_turn_id(params)
        && !provider_turn_id.is_empty()
        && provider_turn_id != turn_id
    {
        return Ok(false);
    }
    if method == "thread/tokenUsage/updated" {
        let source = params
            .get("tokenUsage")
            .filter(|value| value.is_object())
            .unwrap_or(params);
        let Some(usage) = normalize_codex_token_usage(source) else {
            return Ok(false);
        };
        let usage_session = usage_session_id(
            "codex",
            (!provider_thread_id.is_empty()).then_some(provider_thread_id.as_str()),
            None,
        );
        let _activity_changed = append_context_window_updated(
            conn,
            thread_id,
            tracker.turn_id(),
            "codex",
            &usage,
            usage_session.as_deref(),
        )?;
        let payload = json!({
            "threadId": thread_id,
            "turnId": tracker.turn_id(),
            "usage": usage,
            "raw": {
                "source": "codex.app-server.notification",
                "method": method,
                "payload": params,
            },
        });
        if let Err(error) = append_event(
            conn,
            thread_id,
            "thread.token-usage.updated",
            &iso_now_ms(),
            payload,
        ) {
            eprintln!("codex_runner: late usage event failed: {}", error.0);
        }
        return Ok(true);
    }
    let attachments_dir = crate::provider_attachments::attachments_dir();
    if matches!(
        method,
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" | "item/completed"
    ) {
        // Codex raw reasoning content is not user-visible; summary deltas are
        // held until their item completion or the next lifecycle boundary.
        let _ = apply_codex_reasoning_runtime_event(conn, &reasoning, method, params);
    }
    apply_codex_assistant_runtime_event(
        conn,
        &tracker,
        &mut completion_text,
        method,
        params,
        runtime_sequence,
        false,
    );
    if method == "item/agentMessage/delta" {
        tracker.flush_pending_with_conn(conn);
    }
    if method == "item/completed" {
        let item_type = codex_item_type_from_params(params)
            .map(codex_canonical_item_type)
            .unwrap_or("unknown");
        if matches!(item_type, "assistant_message" | "review_exited") {
            let fallback_text = if codex_assistant_message_has_text(
                conn,
                thread_id,
                tracker.message_id(),
            )? {
                None
            } else {
                completion_text.clone()
            };
            tracker.finish_with_conn_and_fallback(
                conn,
                &attachments_dir,
                fallback_text.as_deref(),
            )?;
        }
    }
    if let Ok(mut map) = LATE_CODEX_ASSISTANTS.lock()
        && let Some(current) = map.get_mut(thread_id)
        && Arc::ptr_eq(&current.tracker, &tracker)
    {
        current.completion_text = completion_text;
    }
    Ok(true)
}

fn route_late_codex_notification(thread_id: &str, v: &Value) -> bool {
    let method = v.get("method").and_then(Value::as_str).unwrap_or("");
    if method.is_empty() || v.get("id").is_some() {
        return false;
    }
    let has_entry = LATE_CODEX_ASSISTANTS
        .lock()
        .ok()
        .is_some_and(|map| map.contains_key(thread_id));
    if !has_entry {
        return false;
    }
    let params = v.get("params").unwrap_or(v);
    let Ok(conn) = open_state_rw() else {
        return false;
    };
    if method == "turn/diff/updated" {
        let entry = LATE_CODEX_ASSISTANTS.lock().ok().and_then(|map| {
            map.get(thread_id).map(|entry| {
                (
                    entry.provider_turn_id.clone(),
                    entry.provider_thread_id.clone(),
                    entry.tracker.turn_id().to_string(),
                )
            })
        });
        let Some((provider_turn_id, provider_thread_id, turn_id)) = entry else {
            return false;
        };
        if codex_event_turn_id(params)
            .is_some_and(|event_turn| !provider_turn_id.is_empty() && event_turn != provider_turn_id)
        {
            return false;
        }
        return match ingest_codex_turn_diff_notification(
            &conn,
            thread_id,
            &turn_id,
            &provider_thread_id,
            &provider_turn_id,
            params,
            None,
        ) {
            Ok(()) => true,
            Err(error) => {
                eprintln!("codex_runner: late turn diff ingestion failed: {}", error.0);
                true
            }
        };
    }
    let sequence = next_provider_runtime_sequence();
    match try_apply_codex_late_runtime_event(&conn, thread_id, method, params, sequence) {
        Ok(true) => {
            let entry = LATE_CODEX_ASSISTANTS.lock().ok().and_then(|map| {
                map.get(thread_id).map(|entry| {
                    (
                        entry.tracker.turn_id().to_string(),
                        entry.provider_thread_id.clone(),
                        entry.provider_turn_id.clone(),
                    )
                })
            });
            if let Some((turn_id, provider_thread_id, provider_turn_id)) = entry {
                if let Err(error) = persist_codex_runtime_event(
                    &conn,
                    thread_id,
                    &turn_id,
                    &provider_thread_id,
                    &provider_turn_id,
                    method,
                    params,
                ) {
                    eprintln!("codex_runner: late runtime journal failed: {}", error.0);
                }
            }
            true
        }
        Ok(false) => false,
        Err(error) => {
            eprintln!("codex_runner: late assistant event failed: {}", error.0);
            true
        }
    }
}

fn parse_codex_user_input_questions(params: &Value) -> Vec<Value> {
    params
        .get("questions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|question| {
            let id = question.get("id").and_then(Value::as_str)?.trim().to_string();
            let header = question.get("header").and_then(Value::as_str)?.trim().to_string();
            let prompt = question.get("question").and_then(Value::as_str)?.trim().to_string();
            if id.is_empty() || header.is_empty() || prompt.is_empty() {
                return None;
            }
            let options = question
                .get("options")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter_map(|option| {
                    let label = option.get("label").and_then(Value::as_str)?.trim().to_string();
                    if label.is_empty() {
                        return None;
                    }
                    let description = option
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .unwrap_or(&label)
                        .to_string();
                    Some(json!({"label": label, "description": description}))
                })
                .collect::<Vec<_>>();
            Some(json!({
                "id": id,
                "header": header,
                "question": prompt,
                "options": options,
                "multiSelect": question.get("multiSelect").and_then(Value::as_bool).unwrap_or(false),
            }))
        })
        .collect()
}

fn codex_user_input_answer(value: &Value) -> Value {
    if let Some(text) = value.as_str() {
        return json!({"answers": [text]});
    }
    if let Some(items) = value.as_array() {
        return json!({"answers": items.iter().filter_map(Value::as_str).collect::<Vec<_>>()});
    }
    if let Some(items) = value.get("answers").and_then(Value::as_array) {
        return json!({"answers": items.iter().filter_map(Value::as_str).collect::<Vec<_>>()});
    }
    json!({"answers": []})
}

fn codex_user_input_answers(answers: &Value) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(object) = answers.as_object() {
        for (question_id, value) in object {
            out.insert(question_id.clone(), codex_user_input_answer(value));
        }
    }
    Value::Object(out)
}

struct Rpc {
    stdin: Arc<Mutex<std::process::ChildStdin>>,
    reader: BufReader<std::process::ChildStdout>,
    next_id: i64,
    approval_ctx: Option<CodexApprovalCtx>,
}

#[derive(Clone)]
struct CodexApprovalCtx {
    thread_id: String,
    turn_id: String,
    runtime_mode: String,
    cancelled: Arc<AtomicBool>,
    assistant_text: Option<Arc<AssistantTextTracker>>,
}

fn codex_request_kind(method: &str) -> Option<&'static str> {
    match method {
        "item/commandExecution/requestApproval" => Some("command"),
        "item/fileRead/requestApproval" => Some("file-read"),
        "item/fileChange/requestApproval" => Some("file-change"),
        "item/permissions/requestApproval" => Some("permissions"),
        _ => None,
    }
}

fn codex_request_type(method: &str) -> Option<&'static str> {
    match method {
        "item/commandExecution/requestApproval" => Some("command_execution_approval"),
        "item/fileRead/requestApproval" => Some("file_read_approval"),
        "item/fileChange/requestApproval" => Some("file_change_approval"),
        "item/permissions/requestApproval" => Some("permissions_approval"),
        "mcpServer/elicitation/request" => Some("tool_approval"),
        "applyPatchApproval" => Some("apply_patch_approval"),
        "execCommandApproval" => Some("exec_command_approval"),
        "item/tool/requestUserInput" => Some("tool_user_input"),
        "item/tool/call" => Some("dynamic_tool_call"),
        _ => None,
    }
}

fn codex_approval_detail(params: &Value) -> Option<&str> {
    ["command", "reason", "prompt", "message"]
        .iter()
        .find_map(|key| params.get(*key).and_then(Value::as_str))
        .filter(|detail| !detail.is_empty())
}

fn codex_mcp_session_persist_advertised(params: &Value) -> bool {
    match params.pointer("/_meta/persist") {
        Some(Value::Array(items)) => items.iter().any(|entry| entry.as_str() == Some("session")),
        Some(Value::String(value)) => value == "session",
        _ => false,
    }
}

fn codex_approval_request_payload(
    request_id: &str,
    method: &str,
    request_kind: &str,
    title: &str,
    params: &Value,
) -> Value {
    let request_type = codex_request_type(method);
    let request_kind = request_type
        .and_then(approval_request_kind_from_type)
        .unwrap_or(request_kind);
    let detail = codex_approval_detail(params).unwrap_or(title);
    let mut payload = json!({
        "requestId": request_id,
        "requestKind": request_kind,
        "toolName": title,
        "detail": truncate_activity_detail(detail),
        "providerMethod": method,
        "providerPayload": redact_sensitive_json_fields(params),
    });
    if let Some(request_type) = request_type {
        payload["requestType"] = json!(request_type);
        if let Some(permission_profile) = requested_permission_profile(request_type, params) {
            payload["permissionProfile"] = permission_profile;
        }
        for (key, value) in requested_mcp_tool_call_presentation(request_type, params) {
            payload[key] = value;
        }
    }
    let session_approval_available = if is_mcp_tool_approval(method, params)
        && !codex_mcp_session_persist_advertised(params)
    {
        Some(false)
    } else {
        params
            .get("sessionApprovalAvailable")
            .and_then(Value::as_bool)
    };
    if let Some(available) = session_approval_available {
        payload["sessionApprovalAvailable"] = json!(available);
    }
    payload
}

fn is_mcp_tool_approval(method: &str, params: &Value) -> bool {
    method == "mcpServer/elicitation/request"
        && params
            .pointer("/_meta/codex_approval_kind")
            .and_then(Value::as_str)
            == Some("mcp_tool_call")
}

fn without_null_values(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k.clone(), without_null_values(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(without_null_values).collect()),
        _ => value.clone(),
    }
}

impl Rpc {
    fn write_raw(&self, msg: &Value) -> Result<(), WsErr> {
        let mut s = self.stdin.lock().map_err(|_| err("codex stdin lock"))?;
        s.write_all(msg.to_string().as_bytes())
            .and_then(|_| s.write_all(b"\n"))
            .and_then(|_| s.flush())
            .map_err(|e| err(format!("codex write: {e}")))
    }

    fn read_msg(&mut self) -> Result<Value, WsErr> {
        loop {
            let mut line = String::new();
            let n = self
                .reader
                .read_line(&mut line)
                .map_err(|e| err(format!("codex read: {e}")))?;
            if n == 0 {
                return Err(err("codex app-server closed stdout"));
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
    /// After a terminal turn event this lets late notifications that arrived
    /// in the same read chunk reach the finalized turn's tracker.
    fn take_buffered_notifications(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        loop {
            // The app-server stays alive between turns. Refilling an empty
            // buffer here waits for the next request before settling this one.
            let chunk = self.reader.buffer();
            let Some(pos) = chunk.iter().position(|byte| *byte == b'\n') else {
                break;
            };
            if let Ok(value) = serde_json::from_slice::<Value>(&chunk[..pos]) {
                out.push(value);
            }
            self.reader.consume(pos + 1);
        }
        out
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, WsErr> {
        let id = self.next_id;
        self.next_id += 1;
        self.write_raw(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        loop {
            let v = self.read_msg()?;
            if v.get("id").and_then(Value::as_i64) == Some(id)
                && (v.get("result").is_some() || v.get("error").is_some())
            {
                if let Some(e) = v.get("error") {
                    return Err(err(format!(
                        "codex {method} error: {}",
                        e.get("message").and_then(Value::as_str).unwrap_or("?")
                    )));
                }
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
            if v.get("method").and_then(Value::as_str).is_some()
                && v.get("id").is_none()
                && self
                    .approval_ctx
                    .as_ref()
                    .is_some_and(|ctx| route_late_codex_notification(&ctx.thread_id, &v))
            {
                continue;
            }
            self.answer_server_request(&v)?;
        }
    }

    /// Server→client requests. Native approval methods become pending
    /// interactions and block until `thread.approval.respond` writes the
    /// user's decision, matching the upstream approval-card contract. In
    /// full-access mode they are auto-accepted because the runtime override
    /// already expresses the user's blanket grant. Unknown requests receive
    /// a protocol error instead of a silent approval.
    fn answer_server_request(&mut self, v: &Value) -> Result<(), WsErr> {
        let Some(method) = v.get("method").and_then(Value::as_str) else {
            return Ok(());
        };
        if v.get("id").is_none() || v.get("id").and_then(Value::as_i64) == Some(-1) {
            return Ok(());
        }
        let params = v.get("params").cloned().unwrap_or(Value::Null);
        if method == "item/tool/requestUserInput" {
            if let Some(ctx) = self.approval_ctx.clone() {
                self.handle_user_input_request(v, &params, &ctx)?;
            } else if let Some(rid) = v.get("id").cloned() {
                self.write_raw(&json!({"jsonrpc":"2.0","id":rid,"error":{"code":-32603,"message":"user input is unavailable before turn start"}}))?;
            }
            return Ok(());
        }
        let mcp_approval = is_mcp_tool_approval(method, &params);
        let request_kind = if mcp_approval {
            Some("tool")
        } else {
            codex_request_kind(method)
        };
        let Some(request_kind) = request_kind else {
            if let Some(rid) = v.get("id").cloned() {
                let (result, error) = if method == "mcpServer/elicitation/request" {
                    (
                        Some(json!({"action":"cancel","content":null,"_meta":null})),
                        None,
                    )
                } else {
                    (
                        None,
                        Some(
                            json!({"code":-32601,"message":format!("unsupported server request: {method}")}),
                        ),
                    )
                };
                let mut response = json!({"jsonrpc":"2.0","id":rid});
                if let Some(result) = result {
                    response["result"] = result;
                }
                if let Some(error) = error {
                    response["error"] = error;
                }
                self.write_raw(&response)?;
            }
            return Ok(());
        };
        let Some(ctx) = self.approval_ctx.clone() else {
            self.auto_accept(v, method, request_kind)?;
            return Ok(());
        };
        if ctx.runtime_mode == "full-access" {
            self.auto_accept(v, method, request_kind)?;
        } else {
            self.handle_interactive_approval(v, method, request_kind, &ctx)?;
        }
        Ok(())
    }

    fn auto_accept(
        &mut self,
        v: &Value,
        method: &str,
        _request_kind: &str,
    ) -> Result<(), WsErr> {
        if let Some(rid) = v.get("id").cloned() {
            let params = v.get("params").cloned().unwrap_or(Value::Null);
            let result = if is_mcp_tool_approval(method, &params) {
                json!({"action":"accept","content":null,"_meta":null})
            } else if method == "item/permissions/requestApproval" {
                json!({"permissions": without_null_values(params.get("permissions").unwrap_or(&Value::Null)), "scope":"turn"})
            } else {
                json!({"decision":"accept"})
            };
            self.write_raw(&json!({"jsonrpc":"2.0","id":rid,"result":result}))?;
        }
        Ok(())
    }

    fn handle_user_input_request(
        &mut self,
        v: &Value,
        params: &Value,
        ctx: &CodexApprovalCtx,
    ) -> Result<(), WsErr> {
        let questions = parse_codex_user_input_questions(params);
        let Some(rid) = v.get("id").cloned() else {
            return Ok(());
        };
        if questions.is_empty() {
            self.write_raw(&json!({
                "jsonrpc":"2.0",
                "id":rid,
                "error":{"code":-32602,"message":"item/tool/requestUserInput did not include a renderable question."},
            }))?;
            return Ok(());
        }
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
                "INSERT OR REPLACE INTO projection_pending_interactions \
                 (interaction_kind, request_id, thread_id, turn_id, lifecycle_generation, status, decision, response_command_id, response_requested_at, created_at, resolved_at) \
                 VALUES ('userInput', ?1, ?2, ?3, ?4, 'pending', NULL, NULL, NULL, ?5, NULL)",
                params![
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
                "providerMethod": "item/tool/requestUserInput",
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
                    "SELECT decision FROM projection_pending_interactions \
                     WHERE thread_id=?1 AND request_id=?2 AND interaction_kind='userInput'",
                    params![ctx.thread_id, request_id],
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
        let answers = answers_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .unwrap_or(json!({}));
        let codex_answers = codex_user_input_answers(&answers);
        if let Err(error) = self.write_raw(&json!({
            "jsonrpc":"2.0",
            "id":rid,
            "result":{"answers": codex_answers},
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
                &json!({"requestId": request_id, "answers": codex_answers}),
            );
        }
        Ok(())
    }

    fn handle_interactive_approval(
        &mut self,
        v: &Value,
        method: &str,
        request_kind: &str,
        ctx: &CodexApprovalCtx,
    ) -> Result<(), WsErr> {
        let params = v.get("params").cloned().unwrap_or(Value::Null);
        let request_id = uuid_v4();
        let title = if is_mcp_tool_approval(method, &params) {
            params
                .pointer("/_meta/tool_name")
                .and_then(Value::as_str)
                .or_else(|| {
                    params
                        .get("message")
                        .and_then(Value::as_str)
                        .and_then(|message| {
                            message
                                .strip_prefix("Allow the synara MCP server to run tool \"")?
                                .strip_suffix("\"?")
                        })
                })
                .map(|name| format!("mcp__synara__{name}"))
                .unwrap_or_else(|| "MCP tool call".to_string())
        } else {
            params
                .get("command")
                .or_else(|| params.get("path"))
                .or_else(|| params.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or("Codex approval")
                .to_string()
        };
        let now = iso_now_ms();
        if let Some(assistant_text) = ctx.assistant_text.as_deref() {
            assistant_text.flush_as_row_boundary();
        }
        let mut lifecycle_generation: Option<String> = None;
        if let Ok(c) = open_state_rw() {
            let _ = c.execute_batch("PRAGMA busy_timeout = 5000;");
            lifecycle_generation =
                crate::orchestration_engine::current_provider_lifecycle_generation(
                    &c,
                    &ctx.thread_id,
                );
            if let Err(e) = c.execute(
                "INSERT OR REPLACE INTO projection_pending_interactions                  (interaction_kind, request_id, thread_id, turn_id,                   lifecycle_generation, status, decision,                   response_command_id, response_requested_at,                   created_at, resolved_at)                  VALUES ('approval', ?1, ?2, ?3, ?4, 'pending', NULL,                   NULL, NULL, ?5, NULL)",
                params![
                    request_id,
                    ctx.thread_id,
                    ctx.turn_id,
                    lifecycle_generation,
                    now
                ],
            ) {
                eprintln!("codex_runner: pending approval insert: {e}");
            }
            let mut payload = codex_approval_request_payload(
                &request_id,
                method,
                request_kind,
                &title,
                &params,
            );
            if let Some(generation) = lifecycle_generation.as_deref() {
                payload["lifecycleGeneration"] = json!(generation);
            }
            let _ = append_activity(
                &c,
                &ctx.thread_id,
                &ctx.turn_id,
                "approval",
                "approval.requested",
                approval_requested_summary(Some(
                    codex_request_type(method)
                        .and_then(approval_request_kind_from_type)
                        .unwrap_or(request_kind),
                )),
                &payload,
            );
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        let mut decision: Option<String> = None;
        while decision.is_none() {
            if ctx.cancelled.load(Ordering::SeqCst) || std::time::Instant::now() >= deadline {
                decision = Some("cancel".to_string());
                break;
            }
            if let Ok(c) = open_state_rw() {
                match c.query_row(
                    "SELECT decision FROM projection_pending_interactions                      WHERE thread_id=?1 AND request_id=?2                      AND interaction_kind='approval'",
                    params![ctx.thread_id, request_id],
                    |r| r.get::<_, Option<String>>(0),
                ) {
                    Ok(d) => {
                        if let Some(d) = d {
                            decision = Some(d);
                        }
                    }
                    Err(_) => decision = Some("cancel".to_string()),
                }
            }
            if decision.is_none() {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
        }
        let decision = decision.unwrap_or_else(|| "cancel".to_string());

        let write_result = if let Some(rid) = v.get("id").cloned() {
            let result = if is_mcp_tool_approval(method, &params) {
                let action = match decision.as_str() {
                    "accept" | "acceptForSession" => "accept",
                    "decline" => "decline",
                    _ => "cancel",
                };
                let persist_session =
                    decision == "acceptForSession" && codex_mcp_session_persist_advertised(&params);
                json!({
                    "action": action,
                    "content": null,
                    "_meta": if persist_session { json!({"persist":"session"}) } else { Value::Null },
                })
            } else if method == "item/permissions/requestApproval" {
                let granted = if matches!(decision.as_str(), "accept" | "acceptForSession") {
                    without_null_values(params.get("permissions").unwrap_or(&Value::Null))
                } else {
                    json!({})
                };
                json!({
                    "permissions": granted,
                    "scope": if decision == "acceptForSession" { "session" } else { "turn" },
                })
            } else {
                json!({"decision": decision})
            };
            self.write_raw(&json!({"jsonrpc":"2.0","id":rid,"result":result}))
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
            let request_kind = codex_request_type(method)
                .and_then(approval_request_kind_from_type)
                .unwrap_or(request_kind);
            let mut payload = json!({
                "requestId": request_id,
                "requestKind": request_kind,
                "decision": decision,
            });
            if let Some(request_type) = codex_request_type(method) {
                payload["requestType"] = json!(request_type);
            }
            if let Some(generation) = lifecycle_generation.as_deref() {
                payload["lifecycleGeneration"] = json!(generation);
            }
            let _ = append_activity(
                &c,
                &ctx.thread_id,
                &ctx.turn_id,
                "approval",
                "approval.resolved",
                "Approval resolved",
                &payload,
            );
        }
        if decision == "cancel" && matches!(request_kind, "permissions" | "tool") {
            cancel_turn(&ctx.thread_id);
        }
        Ok(())
    }
}

fn write_json_line(stdin: &mut ChildStdin, value: &Value) -> Result<(), WsErr> {
    stdin
        .write_all(value.to_string().as_bytes())
        .and_then(|_| stdin.write_all(b"\n"))
        .and_then(|_| stdin.flush())
        .map_err(|e| err(format!("codex discovery write: {e}")))
}

fn reasoning_efforts(value: Option<&Value>) -> Vec<Value> {
    value
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|entry| {
            if let Some(value) = entry.as_str() {
                let value = value.trim();
                return (!value.is_empty()).then(|| json!({"value": value}));
            }
            let effort = entry
                .get("reasoningEffort")
                .or_else(|| entry.get("reasoning_effort"))
                .or_else(|| entry.get("value"))
                .and_then(Value::as_str)?
                .trim()
                .to_string();
            if effort.is_empty() {
                return None;
            }
            let mut object = json!({"value": effort});
            if let Some(description) = entry
                .get("description")
                .or_else(|| entry.get("label"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                object["description"] = json!(description);
            }
            Some(object)
        })
        .collect()
}

pub fn parse_codex_models_response(response: &Value) -> Vec<Value> {
    let raw_models = response
        .get("items")
        .or_else(|| response.get("data"))
        .or_else(|| response.get("models"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    let mut models = Vec::new();
    for model in raw_models {
        let slug = model
            .get("id")
            .or_else(|| model.get("slug"))
            .or_else(|| model.get("model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or("")
            .to_string();
        if slug.is_empty() || !seen.insert(slug.clone()) {
            continue;
        }
        let name = model
            .get("name")
            .or_else(|| model.get("displayName"))
            .or_else(|| model.get("display_name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or(&slug)
            .to_string();
        let efforts = reasoning_efforts(
            model
                .get("supportedReasoningEfforts")
                .or_else(|| model.get("supported_reasoning_efforts")),
        );
        let mut out = json!({
            "slug": slug,
            "name": name,
            "supportedReasoningEfforts": efforts,
        });
        let tiers = ["serviceTiers", "service_tiers", "additionalSpeedTiers", "additional_speed_tiers"]
            .iter()
            .find_map(|key| model[*key].as_array())
            .map(Vec::as_slice)
            .unwrap_or_default();
        let tier = |names: &[&str]| {
            tiers.iter().find(|entry| {
                entry.as_str().or_else(|| entry["id"].as_str()).is_some_and(|id| {
                    names.iter().any(|name| id.trim().eq_ignore_ascii_case(name))
                })
            })
        };
        let fast = tier(&["priority", "fast"]);
        let ultrafast = tier(&["ultrafast"]);
        let fast_flag = ["supportsFastMode", "supports_fast_mode", "fastMode", "fast_mode",
            "fastServiceTier", "fast_service_tier"]
            .iter()
            .find_map(|key| model[*key].as_bool());
        if let Some(enabled) = fast_flag.or_else(|| fast.map(|_| true)) {
            out["supportsFastMode"] = json!(enabled);
        }
        if ultrafast.is_some() {
            out["supportsUltrafastMode"] = json!(true);
        }
        for (key, entry) in [("fastModeDescription", fast), ("ultrafastModeDescription", ultrafast)] {
            if let Some(description) = entry.and_then(|row| trimmed_field(row, "description")) {
                out[key] = json!(description);
            }
        }
        if let Some(default_effort) = model
            .get("defaultReasoningEffort")
            .or_else(|| model.get("default_reasoning_effort"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            out["defaultReasoningEffort"] = json!(default_effort);
        }
        if let Some(description) = model
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            out["description"] = json!(description);
        }
        models.push(out);
    }
    models
}

/// Discover the account-aware Codex catalog through the official app-server.
/// Like upstream, `model/list` uses the warm cwd/account-scoped discovery
/// session when no active turn session is available; no credential file is
/// opened or copied by Synara.
pub fn discover_models(cwd: &str, instance_id: Option<&str>) -> Result<Vec<Value>, WsErr> {
    let response = codex_discovery_app_server_request(cwd, "model/list", &json!({}), instance_id)?;
    Ok(parse_codex_models_response(
        response.get("result").unwrap_or(&Value::Null),
    ))
}

fn trimmed_field(record: &Value, key: &str) -> Option<String> {
    record
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn trimmed_string_array(record: &Value, key: &str) -> Vec<String> {
    record
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_codex_plugin_interface(value: Option<&Value>) -> Option<Value> {
    let record = value?.as_object()?;
    let record_value = Value::Object(record.clone());
    let mut out = serde_json::Map::new();
    for key in [
        "displayName",
        "shortDescription",
        "longDescription",
        "developerName",
        "category",
        "websiteUrl",
        "privacyPolicyUrl",
        "termsOfServiceUrl",
        "brandColor",
        "composerIcon",
        "logo",
    ] {
        if let Some(value) = trimmed_field(&record_value, key) {
            out.insert(key.to_string(), json!(value));
        }
    }
    for key in ["capabilities", "defaultPrompt", "screenshots"] {
        let values = trimmed_string_array(&record_value, key);
        if !values.is_empty() {
            out.insert(key.to_string(), json!(values));
        }
    }
    Some(Value::Object(out))
}

fn parse_codex_plugin_summary(plugin: &Value) -> Option<Value> {
    let record = plugin.as_object()?;
    let record_value = Value::Object(record.clone());
    let id = trimmed_field(&record_value, "id")?;
    let name = trimmed_field(&record_value, "name")?;
    let source_path = record
        .get("source")
        .and_then(|source| trimmed_field(source, "path"))?;
    let install_policy = trimmed_field(&record_value, "installPolicy")?;
    let auth_policy = trimmed_field(&record_value, "authPolicy")?;
    if !matches!(
        install_policy.as_str(),
        "NOT_AVAILABLE" | "AVAILABLE" | "INSTALLED_BY_DEFAULT"
    ) || !matches!(auth_policy.as_str(), "ON_INSTALL" | "ON_USE")
    {
        return None;
    }
    let mut out = json!({
        "id": id,
        "name": name,
        "source": {"type": "local", "path": source_path},
        "installed": record.get("installed").and_then(Value::as_bool).unwrap_or(false),
        "enabled": record.get("enabled").and_then(Value::as_bool).unwrap_or(false),
        "installPolicy": install_policy,
        "authPolicy": auth_policy,
    });
    if let Some(interface) = parse_codex_plugin_interface(record.get("interface")) {
        out["interface"] = interface;
    }
    Some(out)
}

fn parse_codex_plugin_list_response(response: &Value) -> Value {
    let result = response
        .get("result")
        .filter(|value| value.is_object())
        .unwrap_or(response);
    let marketplaces = result
        .get("marketplaces")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|marketplace| {
                    let name = trimmed_field(marketplace, "name")?;
                    let path = trimmed_field(marketplace, "path")?;
                    let plugins = marketplace
                        .get("plugins")
                        .and_then(Value::as_array)
                        .map(|plugins| {
                            plugins
                                .iter()
                                .filter_map(parse_codex_plugin_summary)
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    let mut out = json!({
                        "name": name,
                        "path": path,
                        "plugins": plugins,
                    });
                    if let Some(display_name) = marketplace
                        .get("interface")
                        .and_then(|interface| trimmed_field(interface, "displayName"))
                    {
                        out["interface"] = json!({"displayName": display_name});
                    }
                    Some(out)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let marketplace_load_errors = result
        .get("marketplaceLoadErrors")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|error| {
                    Some(json!({
                        "marketplacePath": trimmed_field(error, "marketplacePath")?,
                        "message": trimmed_field(error, "message")?,
                    }))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let featured_plugin_ids = result
        .get("featuredPluginIds")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    json!({
        "marketplaces": marketplaces,
        "marketplaceLoadErrors": marketplace_load_errors,
        "remoteSyncError": trimmed_field(result, "remoteSyncError").map_or(Value::Null, Value::String),
        "featuredPluginIds": featured_plugin_ids,
        "source": "codex-app-server",
        "cached": false,
    })
}

/// Discover Codex plugin marketplaces through a temporary official app-server.
/// Like upstream, the request is account-aware because the official binary reads
/// its own credentials; Synara never opens or copies those credential files.
pub fn discover_plugins(
    cwd: &str,
    instance_id: Option<&str>,
    thread_id: Option<&str>,
    force_reload: bool,
    force_remote_sync: bool,
) -> Result<Value, WsErr> {
    let cwd = cwd.trim();
    let cache_key = json!({
        "cwd": if cwd.is_empty() { Value::Null } else { json!(cwd) },
        "threadId": thread_id.map(str::trim).filter(|value| !value.is_empty()).map(Value::from).unwrap_or(Value::Null),
        "instanceId": instance_id.map(str::trim).filter(|value| !value.is_empty()).unwrap_or("default"),
        "forceRemoteSync": force_remote_sync,
        "auth": discovery_auth_fingerprint(instance_id),
    })
    .to_string();
    if !force_reload {
        if let Some(cached) = discovery_cache_lookup(&DISCOVERY_PLUGINS_CACHE, &cache_key) {
            return Ok(cached);
        }
    }
    let mut params = json!({});
    if !cwd.is_empty() {
        params["cwds"] = json!([cwd]);
    }
    if force_remote_sync {
        params["forceRemoteSync"] = json!(true);
    }
    let response = codex_discovery_app_server_request(cwd, "plugin/list", &params, instance_id)?;
    let parsed = parse_codex_plugin_list_response(&response);
    discovery_cache_store(&DISCOVERY_PLUGINS_CACHE, cache_key, &parsed);
    Ok(parsed)
}

fn parse_codex_skill_descriptor(skill: &Value) -> Option<Value> {
    let record = skill.as_object()?;
    let record_value = Value::Object(record.clone());
    let name = trimmed_field(&record_value, "name")?;
    let path = trimmed_field(&record_value, "path")?;
    let mut out = json!({
        "name": name,
        "path": path,
        "enabled": record.get("enabled").and_then(Value::as_bool) != Some(false),
    });
    if let Some(description) = trimmed_field(&record_value, "description") {
        out["description"] = json!(description);
    }
    if let Some(scope) = trimmed_field(&record_value, "scope") {
        out["scope"] = json!(scope);
    }
    if let Some(interface) = record.get("interface").and_then(Value::as_object) {
        let interface_value = Value::Object(interface.clone());
        let mut parsed = serde_json::Map::new();
        for key in ["displayName", "shortDescription"] {
            if let Some(value) = trimmed_field(&interface_value, key) {
                parsed.insert(key.to_string(), json!(value));
            }
        }
        out["interface"] = Value::Object(parsed);
    }
    if let Some(dependencies) = record.get("dependencies") {
        out["dependencies"] = dependencies.clone();
    }
    Some(out)
}

fn parse_codex_plugin_app_summary(value: &Value) -> Option<Value> {
    let record = value.as_object()?;
    let record_value = Value::Object(record.clone());
    let id = trimmed_field(&record_value, "id")?;
    let name = trimmed_field(&record_value, "name")?;
    let mut out = json!({
        "id": id,
        "name": name,
        "needsAuth": record.get("needsAuth").and_then(Value::as_bool) == Some(true),
    });
    if let Some(description) = trimmed_field(&record_value, "description") {
        out["description"] = json!(description);
    }
    if let Some(install_url) = trimmed_field(&record_value, "installUrl") {
        out["installUrl"] = json!(install_url);
    }
    Some(out)
}

fn parse_codex_plugin_read_response(response: &Value) -> Option<Value> {
    let result = response
        .get("result")
        .filter(|value| value.is_object())
        .unwrap_or(response);
    let plugin_record = result
        .get("plugin")
        .filter(|value| value.is_object())
        .unwrap_or(result);
    let marketplace_name = trimmed_field(plugin_record, "marketplaceName")?;
    let marketplace_path = trimmed_field(plugin_record, "marketplacePath")?;
    let summary = parse_codex_plugin_summary(plugin_record.get("summary")?)?;
    let skills = plugin_record
        .get("skills")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(parse_codex_skill_descriptor)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let apps = plugin_record
        .get("apps")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(parse_codex_plugin_app_summary)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mcp_servers = plugin_record
        .get("mcpServers")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut out = json!({
        "marketplaceName": marketplace_name,
        "marketplacePath": marketplace_path,
        "summary": summary,
        "skills": skills,
        "apps": apps,
        "mcpServers": mcp_servers,
    });
    if let Some(description) = trimmed_field(plugin_record, "description") {
        out["description"] = json!(description);
    }
    Some(out)
}

/// Read one Codex plugin detail through a temporary official app-server.
pub fn read_plugin_detail(
    cwd: &str,
    instance_id: Option<&str>,
    thread_id: Option<&str>,
    marketplace_path: &str,
    plugin_name: &str,
) -> Result<Value, WsErr> {
    let cwd = cwd.trim();
    let _discovery_thread_id = thread_id.map(str::trim).filter(|value| !value.is_empty());
    let cache_key = json!({
        "instanceId": instance_id.map(str::trim).filter(|value| !value.is_empty()).unwrap_or("default"),
        "marketplacePath": marketplace_path.trim(),
        "pluginName": plugin_name.trim(),
        "auth": discovery_auth_fingerprint(instance_id),
    })
    .to_string();
    if let Some(cached) = discovery_cache_lookup(&DISCOVERY_PLUGIN_DETAIL_CACHE, &cache_key) {
        return Ok(cached);
    }
    let response = codex_discovery_app_server_request(
        cwd,
        "plugin/read",
        &json!({
            "marketplacePath": marketplace_path.trim(),
            "pluginName": plugin_name.trim(),
        }),
        instance_id,
    )?;
    let plugin = parse_codex_plugin_read_response(&response)
        .ok_or_else(|| err("plugin/read response did not include a valid plugin payload."))?;
    let parsed = json!({
        "plugin": plugin,
        "source": "codex-app-server",
        "cached": false,
    });
    discovery_cache_store(&DISCOVERY_PLUGIN_DETAIL_CACHE, cache_key, &parsed);
    Ok(parsed)
}

fn parse_codex_skills_list_response(response: &Value, cwd: &str) -> Vec<Value> {
    let result = response
        .get("result")
        .filter(|value| value.is_object())
        .unwrap_or(response);
    let scoped_skills = result
        .get("data")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .find(|item| item.get("cwd").and_then(Value::as_str) == Some(cwd))
                .and_then(|item| item.get("skills"))
                .and_then(Value::as_array)
        });
    let direct_skills = result.get("skills").and_then(Value::as_array);
    let raw_skills = scoped_skills.or(direct_skills);
    let mut skills = raw_skills
        .map(|items| {
            items
                .iter()
                .filter_map(parse_codex_skill_descriptor)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    skills.sort_by(|left, right| {
        left.get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(right.get("name").and_then(Value::as_str).unwrap_or(""))
    });
    skills
}

fn should_retry_skills_list_with_cwd_fallback(error: &WsErr) -> bool {
    let message = error.0.to_lowercase();
    message.contains("skills/list failed")
        && (message.contains("invalid")
            || message.contains("unknown field")
            || message.contains("unrecognized field")
            || message.contains("missing field")
            || message.contains("expected")
            || message.contains("cwds"))
}

/// Discover Codex skills through the official app-server for one workspace.
pub fn discover_skills(
    cwd: &str,
    instance_id: Option<&str>,
    thread_id: Option<&str>,
    force_reload: bool,
) -> Result<Value, WsErr> {
    let cwd = cwd.trim();
    if cwd.is_empty() {
        return Err(err("cwd is required"));
    }
    let cache_key = json!({
        "cwd": cwd,
        "threadId": thread_id.map(str::trim).filter(|value| !value.is_empty()).map(Value::from).unwrap_or(Value::Null),
        "instanceId": instance_id.map(str::trim).filter(|value| !value.is_empty()).unwrap_or("default"),
        "auth": discovery_auth_fingerprint(instance_id),
    })
    .to_string();
    if !force_reload {
        if let Some(cached) = discovery_cache_lookup(&DISCOVERY_SKILLS_CACHE, &cache_key) {
            return Ok(cached);
        }
    }
    let mut params = json!({"cwds": [cwd]});
    if force_reload {
        params["forceReload"] = json!(true);
    }
    let response =
        match codex_discovery_app_server_request(cwd, "skills/list", &params, instance_id) {
            Ok(response) => response,
            Err(error) if should_retry_skills_list_with_cwd_fallback(&error) => {
                let mut fallback_params = json!({"cwd": cwd});
                if force_reload {
                    fallback_params["forceReload"] = json!(true);
                }
                codex_discovery_app_server_request(
                    cwd,
                    "skills/list",
                    &fallback_params,
                    instance_id,
                )?
            }
            Err(error) => return Err(error),
        };
    let parsed = json!({
        "skills": parse_codex_skills_list_response(&response, cwd),
        "source": "codex-app-server",
        "cached": false,
    });
    discovery_cache_store(&DISCOVERY_SKILLS_CACHE, cache_key, &parsed);
    Ok(parsed)
}

fn codex_launch_key(
    runtime_mode: &str,
    selected_model: Option<&str>,
    cwd: &str,
    instance_id: Option<&str>,
) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}",
        runtime_mode,
        selected_model.unwrap_or(""),
        cwd,
        instance_id.unwrap_or(""),
        codex_binary_for_instance(instance_id),
        crate::acp_runner::provider_instance_launch_options_fingerprint("codex", instance_id)
    )
}

/// Start Codex ahead of the first user prompt. The parked app-server already
/// owns a provider thread, so the first real turn only sends `turn/start`.
pub fn prewarm_thread(thread_id: &str) -> Result<bool, WsErr> {
    if has_running_turn(thread_id) {
        return Ok(false);
    }
    if let Ok(parked_map) = PARKED.lock() {
        if parked_map.contains_key(thread_id) {
            return Ok(false);
        }
    }
    let conn = open_state_rw()?;
    let (raw_cwd, turn_runtime_mode, model_selection_json): (String, String, Option<String>) = conn
        .query_row(
            "SELECT COALESCE(NULLIF(working_directory, ''), NULLIF(worktree_path, ''), NULLIF(associated_worktree_path, ''), (SELECT workspace_root FROM projection_projects WHERE project_id=projection_threads.project_id), ''), \
                    COALESCE((SELECT runtime_mode FROM projection_thread_sessions WHERE thread_id=?1), 'full-access'), \
                    model_selection_json \
             FROM projection_threads WHERE thread_id=?1",
            params![thread_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|e| err(format!("codex prewarm thread lookup: {e}")))?;
    let stored_thread: Option<String> = conn
        .query_row(
            "SELECT provider_thread_id FROM projection_thread_sessions WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .ok()
        .flatten()
        .or_else(|| crate::provider_resume::imported_session_id(&conn, thread_id, "codex"));
    let cwd = if !raw_cwd.is_empty() && std::path::Path::new(&raw_cwd).is_dir() {
        raw_cwd
    } else {
        std::env::var("HOME").unwrap_or_else(|_| "/".to_string())
    };
    let model_selection_parsed =
        model_selection_json.and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    let selected_model = model_selection_parsed.as_ref().and_then(|value| {
        value
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    let instance_id = model_selection_parsed
        .as_ref()
        .and_then(|v| v.get("instanceId"))
        .and_then(Value::as_str);
    let launch_key = codex_launch_key(
        &turn_runtime_mode,
        selected_model.as_deref(),
        &cwd,
        instance_id,
    );

    let mut command = codex_process_command(instance_id, Some(std::path::Path::new(&cwd)))?;
    command
        .arg("app-server")
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command
        .spawn()
        .map_err(|e| err(format!("could not launch `codex app-server`: {e}")))?;
    let child_stdin = child.stdin.take().ok_or_else(|| err("codex stdin"))?;
    let stdout = child.stdout.take().ok_or_else(|| err("codex stdout"))?;
    let stdin = Arc::new(Mutex::new(child_stdin));
    let mut rpc = Rpc {
        stdin,
        reader: BufReader::new(stdout),
        next_id: 1,
        approval_ctx: None,
    };
    let prepared = (|| -> Result<String, WsErr> {
        rpc.call(
            "initialize",
            json!({
                "clientInfo": {"name": "synara_desktop", "title": "Synara Desktop", "version": "0.1.0"},
                "capabilities": {"experimentalApi": true},
            }),
        )?;
        rpc.write_raw(&json!({"jsonrpc": "2.0", "method": "initialized"}))?;
        let overrides = runtime_overrides(&turn_runtime_mode);
        let mcp_config = json!({
            "mcpServers": {
                "synara": {
                    "url": crate::agent_gateway_mcp::agent_gateway_url(),
                    "httpHeaders": {
                        "Authorization": format!(
                            "Bearer {}",
                            crate::agent_gateway_mcp::issue_thread_token(&thread_id)
                        ),
                    },
                },
            },
        });
        let mut open_params = json!({
            "cwd": cwd,
            "approvalPolicy": overrides["approvalPolicy"],
            "approvalsReviewer": overrides["approvalsReviewer"],
            "sandbox": overrides["sandbox"],
            "config": mcp_config,
        });
        if let Some(model) = selected_model.as_deref() {
            open_params["model"] = json!(model);
        }
        let (open_method, open_params) = if let Some(sid) = stored_thread.as_deref() {
            open_params["threadId"] = json!(sid);
            open_params["excludeTurns"] = json!(true);
            ("thread/resume", open_params)
        } else {
            open_params["experimentalRawEvents"] = json!(false);
            ("thread/start", open_params)
        };
        let open_res = rpc.call(open_method, open_params)?;
        open_res
            .pointer("/thread/id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                open_res
                    .get("threadId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .ok_or_else(|| err(format!("{open_method} returned no thread id")))
    })();
    match prepared {
        Ok(provider_thread_id) => {
            let lifecycle_generation =
                if crate::orchestration_engine::current_provider_lifecycle_generation(
                    &conn, thread_id,
                )
                .is_some()
                {
                    match crate::orchestration_engine::provider_session_started(
                        &conn,
                        thread_id,
                        "codex",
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
            let parked = ParkedCodex {
                child,
                rpc,
                provider_thread_id,
                launch_key,
                lifecycle_generation,
            };
            let registered = if let Ok(mut parked_map) = PARKED.lock() {
                parked_map.insert(thread_id.to_string(), parked);
                true
            } else {
                drop_parked(parked);
                false
            };
            if registered {
                crate::parked_lru::register(thread_id, "codex");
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

/// Compact a warm Codex thread through the app-server's native control
/// request. Unlike Pi/OpenCode there is no process-local transcript copy here:
/// the official binary summarizes its own thread state and Synara only awaits
/// the acknowledgement.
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
    let provider_thread_id = parked.provider_thread_id.clone();
    let result = parked
        .rpc
        .call(
            "thread/compact/start",
            json!({"threadId": provider_thread_id}),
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
            crate::parked_lru::register(thread_id, "codex");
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

fn codex_collaboration_instructions(plan: bool) -> String {
    if plan {
        format!(
            "<collaboration_mode># Plan Mode (Conversational)\n\nYou are in **Plan Mode** until developer instructions explicitly end it. Plan execution; do not perform it. You may inspect, search, test and otherwise gather facts only when those actions do not mutate repo-tracked state. Do not edit files, apply patches, run rewriting formatters/codegen, or execute plan-implementing side effects. Explore discoverable facts before asking. Use the request_user_input tool for decisions that materially change the plan, meaningful tradeoffs, or information that cannot be discovered. Ask only questions that cannot be answered locally. Continue until the specification is decision-complete. When final, emit exactly one Markdown plan wrapped in <proposed_plan> on its own line and </proposed_plan> on its own line. The plan must include title, summary, API/interface changes, tests, assumptions, and defaults. Do not ask whether to proceed.\n</collaboration_mode>{}\n\n{}",
            crate::harness_policy::browser_routing_instructions(),
            crate::harness_policy::harness_policy(),
        )
    } else {
        format!(
            "<collaboration_mode># Collaboration Mode: Default\n\nYou are now in Default mode. Previous collaboration-mode instructions are inactive. The request_user_input tool is unavailable in Default mode. Prefer reasonable assumptions and execution over stopping to ask questions; ask directly in plain text only when local context cannot answer a high-risk question.\n</collaboration_mode>{}\n\n{}",
            crate::harness_policy::browser_routing_instructions(),
            crate::harness_policy::harness_policy(),
        )
    }
}

pub fn supports_provider(provider: &str) -> bool {
    provider == "codex"
}

pub fn start_turn(thread_id: String, message_id: String, text: String, cwd: String) {
    let registration = match TurnRegistration::reserve(thread_id.clone()) {
        Ok(registration) => registration,
        Err(error) => {
            eprintln!("codex_runner: could not start turn: {}", error.0);
            return;
        }
    };
    let text = crate::bots::provider_prompt_text(&thread_id, &message_id, &text);
    std::thread::spawn(move || {
        if let Err(e) = run_turn(&thread_id, &message_id, &text, &cwd, registration) {
            eprintln!("codex_runner: turn failed for {thread_id}: {}", e.0);
        }
    });
}

fn run_turn(
    thread_id: &str,
    message_id: &str,
    text: &str,
    cwd: &str,
    registration: TurnRegistration,
) -> Result<(), WsErr> {
    let cancelled = registration.cancelled.clone();
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;

    let stored_thread: Option<String> = conn
        .query_row(
            "SELECT provider_thread_id FROM projection_thread_sessions WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .ok()
        .flatten()
        .or_else(|| crate::provider_resume::imported_session_id(&conn, thread_id, "codex"));

    let turn_id = uuid_v4();
    let assistant_msg_id = uuid_v4();
    let now = iso_now_ms();
    let mut plan_source = crate::acp_runner::adopt_or_insert_turn(
        &conn,
        thread_id,
        &turn_id,
        message_id,
        &assistant_msg_id,
        &now,
    )?;
    // This run is the next turn lifecycle boundary: settle any late buffered
    // text still held by the previous finalized turn.
    if let Err(error) = settle_late_codex_assistants_for_thread(
        &conn,
        thread_id,
        &crate::provider_attachments::attachments_dir(),
    ) {
        eprintln!("codex_runner: late assistant settle failed: {}", error.0);
    }
    let assistant_delivery_mode = turn_start_delivery_mode(&conn, thread_id, message_id);
    let assistant_text = Arc::new(AssistantTextTracker::new(
        assistant_delivery_mode == "buffered",
        thread_id,
        &assistant_msg_id,
        &turn_id,
    ));
    let codex_reasoning = Arc::new(CodexReasoningTracker::new(thread_id, &turn_id));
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
         VALUES (?1, 'running', 'codex', NULL, ?2, ?3, NULL, ?4, \
          COALESCE((SELECT runtime_mode FROM projection_thread_sessions WHERE thread_id = ?1), 'full-access'))",
        params![thread_id, stored_thread, turn_id, now],
    )
    .map_err(|e| err(format!("session start: {e}")))?;
    session_set_event(
        &conn,
        thread_id,
        &json!({
            "threadId": thread_id,
            "status": "running",
            "providerName": "codex",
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

    let cwd = if !cwd.is_empty() && std::path::Path::new(cwd).is_dir() {
        cwd.to_string()
    } else {
        std::env::var("HOME").unwrap_or_else(|_| "/".to_string())
    };
    let (model_selection_raw, interaction_mode): (Option<String>, String) = conn
        .query_row(
            "SELECT model_selection_json, interaction_mode FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| Ok((r.get(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default())),
        )
        .unwrap_or((None, "default".to_string()));
    let model_selection: Value = model_selection_raw
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or(Value::Null);
    let selected_model: Option<String> = model_selection
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string);
    let selected_effort: Option<String> = model_selection
        .pointer("/options/reasoningEffort")
        .and_then(Value::as_str)
        .or_else(|| {
            model_selection
                .pointer("/options/effort")
                .and_then(Value::as_str)
        })
        .map(str::to_string);
    let selected_service_tier: Option<String> = if model_selection
        .pointer("/options/serviceTier")
        .and_then(Value::as_str)
        == Some("ultrafast")
    {
        Some("ultrafast".to_string())
    } else {
        match model_selection
            .pointer("/options/fastMode")
            .and_then(Value::as_bool)
        {
            Some(true) => Some("fast".to_string()),
            Some(false) => Some("default".to_string()),
            None => None,
        }
    };

    let launch_key = codex_launch_key(
        &turn_runtime_mode,
        selected_model.as_deref(),
        &cwd,
        model_selection.get("instanceId").and_then(Value::as_str),
    );
    let approval_ctx = CodexApprovalCtx {
        thread_id: thread_id.to_string(),
        turn_id: turn_id.clone(),
        runtime_mode: turn_runtime_mode.clone(),
        cancelled: cancelled.clone(),
        assistant_text: Some(assistant_text.clone()),
    };
    let session_generation: Option<String>;
    let (mut child, mut rpc, reused_thread) =
        if let Some(mut parked) = take_parked(thread_id, &launch_key) {
            session_generation = if parked.lifecycle_generation.is_none() {
                match crate::orchestration_engine::provider_session_started(
                    &conn,
                    thread_id,
                    "codex",
                    &turn_runtime_mode,
                    &iso_now_ms(),
                ) {
                    Ok(generation) => Some(generation),
                    Err(error) => {
                        drop_parked(parked);
                        return Err(error);
                    }
                }
            } else {
                crate::orchestration_engine::current_provider_lifecycle_generation(
                    &conn, thread_id,
                )
            };
            parked.rpc.approval_ctx = Some(approval_ctx.clone());
            let provider_thread_id = parked.provider_thread_id.clone();
            (parked.child, parked.rpc, Some(provider_thread_id))
        } else {
            let mut command = codex_process_command(
                model_selection.get("instanceId").and_then(Value::as_str),
                Some(std::path::Path::new(&cwd)),
            )?;
            command
                .arg("app-server")
                .current_dir(&cwd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let child: Child = match command.spawn() {
                Ok(c) => c,
                Err(e) => {
                    let _ = set_turn_state(&conn, thread_id, &turn_id, "error", true);
                    let msg = format!("could not launch `codex app-server`: {e}");
                    let _ = set_session(&conn, thread_id, "error", Some(""), Some(&msg), None);
                    let _ = session_set_event(
                        &conn,
                        thread_id,
                        &json!({
                            "threadId": thread_id,
                            "status": "error",
                            "providerName": "codex",
                            "activeTurnId": null,
                            "runtimeMode": turn_runtime_mode,
                            "lastError": msg,
                            "updatedAt": iso_now_ms(),
                        }),
                    );
                    crate::orchestration_engine::provider_turn_ended(
                        &conn, thread_id, &turn_id, "error",
                    );
                    return Err(err(msg));
                }
            };
            session_generation = Some(crate::orchestration_engine::provider_session_started(
                &conn,
                thread_id,
                "codex",
                &turn_runtime_mode,
                &iso_now_ms(),
            )?);
            let mut child = child;
            let child_stdin = child.stdin.take().ok_or_else(|| err("codex stdin"))?;
            let stdout = child.stdout.take().ok_or_else(|| err("codex stdout"))?;
            let stdin = Arc::new(Mutex::new(child_stdin));
            let rpc = Rpc {
                stdin,
                reader: BufReader::new(stdout),
                next_id: 1,
                approval_ctx: Some(approval_ctx.clone()),
            };
            (child, rpc, None)
        };
    let stdin = rpc.stdin.clone();

    let mut active_provider_thread_id: Option<String> = None;
    let mut usage_windows = json!({});
    let mut final_usage: Option<Value> = None;
    let mut usage_limit_error = false;
    let result = (|| -> Result<String, WsErr> {
        if cancelled.load(Ordering::SeqCst) {
            return Ok("cancelled".into());
        }
        let provider_thread_id = if let Some(reused) = reused_thread.clone() {
            reused
        } else {
            rpc.call(
                "initialize",
                json!({
                    "clientInfo": {"name": "synara_desktop", "title": "Synara Desktop", "version": "0.1.0"},
                    "capabilities": {"experimentalApi": true},
                }),
            )?;
            rpc.write_raw(&json!({"jsonrpc": "2.0", "method": "initialized"}))?;

            let overrides = runtime_overrides(&turn_runtime_mode);
            let mcp_config = json!({
                "mcpServers": {
                    "synara": {
                        "url": crate::agent_gateway_mcp::agent_gateway_url(),
                        "httpHeaders": {
                            "Authorization": format!(
                                "Bearer {}",
                                crate::agent_gateway_mcp::issue_thread_token(&thread_id)
                            ),
                        },
                    },
                },
            });
            let mut open_params = json!({
                "cwd": cwd,
                "approvalPolicy": overrides["approvalPolicy"],
                "approvalsReviewer": overrides["approvalsReviewer"],
                "sandbox": overrides["sandbox"],
                "config": mcp_config,
            });
            if let Some(model) = selected_model.as_deref() {
                open_params["model"] = json!(model);
            }
            let (open_method, open_params) = if let Some(sid) = stored_thread.as_deref() {
                open_params["threadId"] = json!(sid);
                open_params["excludeTurns"] = json!(true);
                ("thread/resume", open_params)
            } else {
                open_params["experimentalRawEvents"] = json!(false);
                ("thread/start", open_params)
            };
            let open_res = rpc.call(open_method, open_params)?;
            open_res
                .pointer("/thread/id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    open_res
                        .get("threadId")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .ok_or_else(|| err(format!("{open_method} returned no thread id")))?
        };
        active_provider_thread_id = Some(provider_thread_id.clone());

        // Fresh sessions get the host policy + browser routing rules
        // prepended to the first prompt; resumed threads already carry it.
        let prompt_text = if stored_thread.is_none() {
            format!("{}{}", crate::harness_policy::first_prompt_prefix(), text)
        } else {
            text.to_string()
        };
        let attachments = crate::provider_attachments::message_attachments(thread_id, message_id)?;
        let prompt_text = crate::provider_attachments::append_file_attachments_prompt_block(
            &prompt_text,
            &attachments,
            false,
        );
        let mut input_items = Vec::new();
        if !prompt_text.is_empty() {
            input_items.push(json!({
                "type": "text",
                "text": prompt_text,
                "text_elements": [],
            }));
        }
        for attachment in &attachments {
            if attachment.get("type").and_then(Value::as_str) != Some("image") {
                continue;
            }
            let Some(path) = crate::provider_attachments::resolve_attachment_path(attachment)
            else {
                return Err(err("invalid attachment id"));
            };
            input_items.push(json!({
                "type": "localImage",
                "path": path.to_string_lossy(),
            }));
        }
        if input_items.is_empty() {
            return Err(err("turn input must include text or attachments"));
        }
        let mut turn_params = json!({
            "threadId": provider_thread_id,
            "input": input_items,
            "summary": "auto",
        });
        if let Some(model) = selected_model.as_deref() {
            turn_params["model"] = json!(model);
        }
        if let Some(effort) = selected_effort.as_deref() {
            turn_params["effort"] = json!(effort);
        }
        if let Some(service_tier) = selected_service_tier.as_deref() {
            turn_params["serviceTier"] = json!(service_tier);
        }
        let plan_mode = interaction_mode == "plan";
        let collaboration_model = selected_model
            .clone()
            .unwrap_or_else(|| "gpt-6.2-sol".to_string());
        turn_params["collaborationMode"] = json!({
            "mode": if plan_mode { "plan" } else { "default" },
            "settings": {
                "model": collaboration_model,
                "reasoning_effort": selected_effort.clone().unwrap_or_else(|| "medium".to_string()),
                "developer_instructions": codex_collaboration_instructions(plan_mode),
            },
        });
        if cancelled.load(Ordering::SeqCst) {
            return Ok("cancelled".into());
        }
        let turn_res = rpc.call("turn/start", turn_params)?;
        plan_source.started(&conn, thread_id);
        let provider_turn_id = turn_res
            .pointer("/turn/id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        let stopped_during_start = {
            let mut map = RUNNING.lock().map_err(|_| err("running map"))?;
            let turn = map.get_mut(thread_id).ok_or_else(|| err("Missing Codex turn"))?;
            turn.target = Some(TurnTarget {
                stdin: stdin.clone(),
                thread_ref: provider_thread_id.clone(),
                turn_ref: provider_turn_id.clone(),
            });
            cancelled.load(Ordering::SeqCst)
        };
        if stopped_during_start {
            cancel_turn(thread_id);
            return Ok("cancelled".into());
        }
        let _active_assistant_guard =
            crate::acp_runner::register_active_assistant_tracker(thread_id, assistant_text.clone());
        set_session(
            &conn,
            thread_id,
            "running",
            Some(&turn_id),
            None,
            Some(&provider_thread_id),
        )?;

        let mut flushed_first_word = false;
        let mut last_flush = std::time::Instant::now();
        let mut completion_text: Option<String> = None;
        let mut completed_plan = None;
        // codex multi-agent v2: agentThreadId -> (child thread id, child message id)
        let mut subagent_threads: std::collections::HashMap<String, (String, String)> =
            std::collections::HashMap::new();
        // Streaming text of each child agent, flushed on the same cadence as
        // the main thread so child transcripts grow live instead of at exit.
        let mut child_text_bufs: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        let terminal: Result<&str, WsErr> = loop {
            let v = match rpc.read_msg() {
                Ok(value) => value,
                Err(error) => break Err(error),
            };
            let method = v.get("method").and_then(Value::as_str).unwrap_or("");
            let params = v.get("params").unwrap_or(&v);
            if !provider_turn_id.is_empty()
                && codex_event_turn_id(params)
                    .is_some_and(|event_turn| event_turn != provider_turn_id)
            {
                // A late notification for the previous finalized turn must not
                // be folded into this turn's message.
                if !method.is_empty() {
                    let _ = route_late_codex_notification(thread_id, &v);
                }
                continue;
            }
            let runtime_sequence = if method.is_empty() {
                None
            } else {
                Some(next_provider_runtime_sequence())
            };
            if !method.is_empty() {
                if method == "turn/diff/updated" {
                    if let Err(error) = ingest_codex_turn_diff_notification(
                        &conn,
                        thread_id,
                        &turn_id,
                        &provider_thread_id,
                        &provider_turn_id,
                        params,
                        Some(std::path::Path::new(&cwd)),
                    ) {
                        eprintln!("codex_runner: turn diff ingestion failed: {}", error.0);
                    }
                } else {
                    if let Err(error) = persist_codex_runtime_event(
                        &conn,
                        thread_id,
                        &turn_id,
                        &provider_thread_id,
                        &provider_turn_id,
                        method,
                        params,
                    ) {
                        eprintln!("codex_runner: runtime journal failed: {}", error.0);
                    }
                }
            }
            let owner = event_thread_id(&v);
            let child_owned = owner
                .as_ref()
                .is_some_and(|thread| subagent_threads.contains_key(thread));
            if plan_mode && !child_owned && method == "item/completed"
                && params["item"]["type"] == "plan"
            {
                completed_plan = params["item"]["text"].as_str().map(str::trim)
                    .filter(|plan| !plan.is_empty()).map(str::to_owned);
            }
            if let Some(runtime_sequence) = runtime_sequence {
                apply_codex_assistant_runtime_event(
                    &conn,
                    &assistant_text,
                    &mut completion_text,
                    method,
                    params,
                    runtime_sequence,
                    child_owned,
                );
                if !child_owned
                    && let Err(error) =
                        apply_codex_reasoning_runtime_event(&conn, &codex_reasoning, method, params)
                {
                    eprintln!("codex_runner: reasoning event failed: {}", error.0);
                }
            }
            if method == "account/rateLimits/updated" {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                crate::provider_usage::persist("codex", model_selection["instanceId"].as_str(), params);
                if let Some(next) =
                    crate::usage_limit::codex_usage_limit_windows(&usage_windows, params, now_ms)
                {
                    usage_windows = next;
                }
            }
            if method == "thread/tokenUsage/updated" {
                if let Err(error) = apply_codex_live_token_usage(
                    &conn,
                    thread_id,
                    &turn_id,
                    &provider_thread_id,
                    params,
                ) {
                    eprintln!("codex_runner: context window activity failed: {}", error.0);
                }
            }
            match method {
                "item/started" | "item/updated" | "item/completed" => {
                    // Codex multi-agent v2 announces spawned subagents with
                    // subAgentActivity items (upstream CodexAdapter): mirror
                    // them as native child threads named after the task.
                    let item = v.pointer("/params/item").cloned().unwrap_or(Value::Null);
                    if item.get("type").and_then(Value::as_str) == Some("subAgentActivity") {
                        let agent_tid = item
                            .get("agentThreadId")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
                        if !agent_tid.is_empty() && !subagent_threads.contains_key(agent_tid) {
                            let task_name = item
                                .get("agentPath")
                                .and_then(Value::as_str)
                                .and_then(|p| p.split('/').filter(|seg| !seg.is_empty()).last())
                                .unwrap_or("Subagent task");
                            if let Some(ids) =
                                crate::subagent_threads::ensure_subagent_thread_titled(
                                    thread_id, task_name,
                                )
                            {
                                crate::subagent_threads::append_subagent_text(
                                    &ids.0,
                                    &ids.1,
                                    &format!("Subagent started: {task_name}\n"),
                                    true,
                                );
                                subagent_threads.insert(agent_tid.to_string(), ids);
                            }
                        }
                        if let Some((child_tid, child_msg)) = subagent_threads.get(agent_tid) {
                            if !kind.is_empty() && kind != "started" {
                                crate::subagent_threads::append_subagent_text(
                                    child_tid,
                                    child_msg,
                                    &format!("Subagent {kind}\n"),
                                    true,
                                );
                                crate::subagent_threads::append_subagent_text(
                                    child_tid, child_msg, "", false,
                                );
                            }
                        }
                    }
                }
                "item/agentMessage/delta" => {
                    if let Some(d) = params.get("delta").and_then(Value::as_str) {
                        // Multi-agent v2: events carry the thread they belong
                        // to; a child agent's deltas go to its own transcript.
                        if child_owned {
                            child_text_bufs
                                .entry(owner.unwrap_or_default())
                                .or_default()
                                .push_str(d);
                        }
                    }
                }
                "turn/completed" => {
                    final_usage = v.get("params").cloned();
                    break Ok("completed");
                }
                "turn/aborted" => break Ok("cancelled"),
                "error" => {
                    let will_retry = v
                        .pointer("/params/willRetry")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if !will_retry {
                        let error_obj = v.pointer("/params/error").cloned().unwrap_or(Value::Null);
                        let code = error_obj
                            .get("codexErrorInfo")
                            .or_else(|| error_obj.get("codex_error_info"))
                            .and_then(|info| {
                                if let Some(s) = info.as_str() {
                                    Some(s.to_string())
                                } else {
                                    info.as_object().and_then(|o| {
                                        if o.len() == 1 {
                                            o.keys().next().cloned()
                                        } else {
                                            None
                                        }
                                    })
                                }
                            });
                        if crate::usage_limit::is_codex_usage_limit_error(
                            code.as_deref(),
                            &error_obj,
                        ) {
                            usage_limit_error = true;
                        }
                        let msg = error_obj
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("codex turn error")
                            .to_string();
                        break Err(err(msg));
                    }
                }
                "" => {
                    // Bare response frames (e.g. turn/interrupt reply).
                }
                _ => {
                    if v.get("id").is_some() {
                        if let Err(error) = rpc.answer_server_request(&v) {
                            break Err(error);
                        }
                    }
                }
            }
            let should_flush_first =
                !flushed_first_word && assistant_text.has_pending();
            if should_flush_first || last_flush.elapsed().as_millis() >= 60 {
                if assistant_text.has_pending() {
                    assistant_text.flush_pending_with_conn(&conn);
                    flushed_first_word = true;
                }
                for (owner, buf) in child_text_bufs.iter_mut() {
                    if buf.is_empty() {
                        continue;
                    }
                    if let Some((child_tid, child_msg)) = subagent_threads.get(owner) {
                        crate::subagent_threads::append_subagent_text(
                            child_tid, child_msg, buf, true,
                        );
                        buf.clear();
                    }
                }
                last_flush = std::time::Instant::now();
            }
        };
        for (owner, buf) in child_text_bufs.iter_mut() {
            if buf.is_empty() {
                continue;
            }
            if let Some((child_tid, child_msg)) = subagent_threads.get(owner) {
                crate::subagent_threads::append_subagent_text(child_tid, child_msg, buf, true);
                buf.clear();
            }
        }
        let attachments_dir = crate::provider_attachments::attachments_dir();
        let terminal_status = if matches!(&terminal, Ok(reason) if *reason == "completed") {
            "completed"
        } else {
            "failed"
        };
        if let Err(error) = codex_reasoning.settle_buffers(&conn, terminal_status) {
            eprintln!("codex_runner: final reasoning settle failed: {}", error.0);
        }
        if let Err(error) = finish_codex_assistant_message(
            &conn,
            &assistant_text,
            completion_text.as_deref(),
            thread_id,
            &assistant_msg_id,
            &attachments_dir,
        ) {
            eprintln!("codex_runner: final assistant settle failed: {}", error.0);
        }
        if plan_mode && terminal_status == "completed" {
            let markdown = completed_plan.or_else(|| {
                crate::acp_runner::extract_proposed_plan_markdown(completion_text.as_deref()?)
            });
            if let Some(markdown) = markdown {
                let now = iso_now_ms();
                let plan = json!({
                    "id": format!("codex-plan-{turn_id}"), "turnId": turn_id,
                    "planMarkdown": markdown, "implementedAt": null,
                    "implementationThreadId": null, "createdAt": now, "updatedAt": now,
                });
                if let Err(error) = crate::orchestration_engine::upsert_proposed_plan_projection(thread_id, &plan) {
                    eprintln!("codex_runner: failed to save proposed plan: {}", error.0);
                }
            }
        }
        // Keep the finalized tracker available for late provider events; the
        // next turn boundary or exit settles any held late buffered text.
        register_late_codex_assistant(
            thread_id,
            &provider_turn_id,
            &provider_thread_id,
            assistant_text.clone(),
            completion_text.clone(),
            codex_reasoning.clone(),
            terminal_status,
        );
        for late in rpc.take_buffered_notifications() {
            let method = late
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("");
            if method.is_empty() {
                continue;
            }
            let params = late.get("params").unwrap_or(&late);
            let belongs_to_turn = codex_event_turn_id(params)
                .is_none_or(|tid| provider_turn_id.is_empty() || tid == provider_turn_id);
            if !belongs_to_turn {
                continue;
            }
            if method == "turn/diff/updated" {
                if let Err(error) = ingest_codex_turn_diff_notification(
                    &conn,
                    thread_id,
                    &turn_id,
                    &provider_thread_id,
                    &provider_turn_id,
                    params,
                    Some(std::path::Path::new(&cwd)),
                ) {
                    eprintln!("codex_runner: late turn diff ingestion failed: {}", error.0);
                }
                continue;
            }
            let sequence = next_provider_runtime_sequence();
            match try_apply_codex_late_runtime_event(
                &conn, thread_id, method, params, sequence,
            ) {
                Ok(true) => {
                    if let Err(error) = persist_codex_runtime_event(
                        &conn,
                        thread_id,
                        &turn_id,
                        &provider_thread_id,
                        &provider_turn_id,
                        method,
                        params,
                    ) {
                        eprintln!("codex_runner: late runtime journal failed: {}", error.0);
                    }
                }
                Ok(false) => {}
                Err(error) => {
                    eprintln!("codex_runner: late assistant event failed: {}", error.0)
                }
            }
        }
        let terminal = terminal?;
        Ok(terminal.to_string())
    })();

    drop(registration);
    let cancelled_flag = cancelled.load(Ordering::SeqCst);
    let parkable = matches!(result, Ok(ref reason) if reason == "completed")
        && !cancelled_flag
        && child.try_wait().ok().flatten().is_none();
    if !parkable {
        // An exiting or errored session has no later lifecycle boundary:
        // settle held late buffered text before dropping the process.
        if let Ok(conn) = open_state_rw() {
            let attachments_dir = crate::provider_attachments::attachments_dir();
            let _ = settle_late_codex_assistants_for_thread(&conn, thread_id, &attachments_dir);
        }
        clear_late_codex_assistants_for_thread(thread_id);
    }
    let session_exited = !parkable;
    if parkable {
        let registered = if let (Some(provider_thread_id), Ok(mut parked_map)) =
            (active_provider_thread_id.clone(), PARKED.lock())
        {
            rpc.approval_ctx = None;
            parked_map.insert(
                thread_id.to_string(),
                ParkedCodex {
                    child,
                    rpc,
                    provider_thread_id,
                    launch_key,
                    lifecycle_generation: session_generation.clone(),
                },
            );
            true
        } else {
            false
        };
        if registered {
            crate::parked_lru::register(thread_id, "codex");
        }
    } else {
        let _ = child.kill();
        let _ = child.wait();
    }

    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    match result {
        Ok(reason) => {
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
                "codex",
                final_usage.as_ref(),
                None,
            );
            set_turn_state(&conn, thread_id, &turn_id, state, true)?;
            if state == "completed" {
                crate::checkpointing::capture_turn_checkpoint(
                    thread_id,
                    &turn_id,
                    std::path::PathBuf::from(&cwd),
                );
            }
            set_session(&conn, thread_id, status, Some(""), None, None)?;
            session_set_event(
                &conn,
                thread_id,
                &json!({
                    "threadId": thread_id,
                    "status": status,
                    "providerName": "codex",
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
                "codex",
                final_usage.as_ref(),
                Some(&format!("{:?}", e)),
            );
            set_turn_state(&conn, thread_id, &turn_id, state, true)?;
            if !cancelled_flag && usage_limit_error {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                if let Some(reset_at) =
                    crate::usage_limit::usage_limit_reset_at(&usage_windows, now_ms)
                {
                    let _ = crate::orchestration_engine::dispatch_usage_limit_detection(
                        &conn, thread_id, &turn_id, &reset_at, "codex",
                    );
                }
            }
            set_session(&conn, thread_id, status, Some(""), Some(&e.0), None)?;
            session_set_event(
                &conn,
                thread_id,
                &json!({
                    "threadId": thread_id,
                    "status": status,
                    "providerName": "codex",
                    "activeTurnId": null,
                    "runtimeMode": turn_runtime_mode,
                    "lastError": e.0,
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

/// Multi-agent v2 frames name the thread they belong to at several levels;
/// upstream reads the same keys (CodexAdapter). Absent means the root thread.
fn event_thread_id(v: &Value) -> Option<String> {
    let keys = ["thread_id", "threadId", "threadID", "thread"];
    for ptr in ["/params", "/params/msg", "/params/item"] {
        if let Some(obj) = v.pointer(ptr) {
            for key in keys {
                if let Some(s) = obj.get(key).and_then(Value::as_str) {
                    if !s.is_empty() {
                        return Some(s.to_string());
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use rusqlite::params;
    use serde_json::{Value, json};

    #[test]
    fn interrupt_during_startup_belongs_only_to_the_reserved_turn() {
        let id = super::uuid_v4();
        let turn = super::TurnRegistration::reserve(id.clone()).unwrap();
        assert!(super::TurnRegistration::reserve(id.clone()).is_err());
        super::cancel_turn(&id);
        assert!(turn.cancelled.load(super::Ordering::SeqCst));
        drop(turn);
        assert!(!super::has_running_turn(&id));
        let next = super::TurnRegistration::reserve(id).unwrap();
        assert!(!next.cancelled.load(super::Ordering::SeqCst));
    }

    #[test]
    fn parses_plugin_list_response_metadata() {
        let parsed = super::parse_codex_plugin_list_response(&json!({
            "result": {
                "marketplaces": [{
                    "name": " openai-curated ",
                    "path": "/Users/test/.agents/plugins/marketplace.json",
                    "interface": {"displayName": " OpenAI Curated "},
                    "plugins": [{
                        "id": "plugin/github",
                        "name": "github",
                        "source": {"path": "/Users/test/.codex/plugins/cache/openai-curated/github"},
                        "installed": true,
                        "enabled": true,
                        "installPolicy": "INSTALLED_BY_DEFAULT",
                        "authPolicy": "ON_USE",
                        "interface": {
                            "displayName": "GitHub",
                            "shortDescription": "Inspect repositories and pull requests",
                            "capabilities": ["pull_requests", "issues", " "],
                            "defaultPrompt": ["Help with repository tasks"],
                            "websiteUrl": "https://github.com",
                            "brandColor": "#24292f",
                            "composerIcon": "github",
                            "logo": "https://example.com/github-logo.png",
                            "screenshots": ["https://example.com/github.png"]
                        }
                    }, {
                        "id": "plugin/broken",
                        "name": "broken",
                        "source": {"path": "/broken"},
                        "installPolicy": "UNKNOWN",
                        "authPolicy": "ON_USE"
                    }]
                }],
                "marketplaceLoadErrors": [{
                    "marketplacePath": "/broken/marketplace.json",
                    "message": "Invalid marketplace manifest"
                }],
                "featuredPluginIds": ["plugin/github", " "],
                "remoteSyncError": " Remote sync unavailable "
            }
        }));
        assert_eq!(parsed["source"], "codex-app-server");
        assert_eq!(parsed["cached"], false);
        assert_eq!(parsed["remoteSyncError"], "Remote sync unavailable");
        assert_eq!(parsed["featuredPluginIds"], json!(["plugin/github"]));
        assert_eq!(parsed["marketplaceLoadErrors"][0]["marketplacePath"], "/broken/marketplace.json");
        let marketplace = &parsed["marketplaces"][0];
        assert_eq!(marketplace["name"], "openai-curated");
        assert_eq!(marketplace["interface"]["displayName"], "OpenAI Curated");
        assert_eq!(marketplace["plugins"].as_array().expect("plugins").len(), 1);
        let plugin = &marketplace["plugins"][0];
        assert_eq!(plugin["source"]["type"], "local");
        assert_eq!(plugin["interface"]["logo"], "https://example.com/github-logo.png");
        assert_eq!(plugin["interface"]["composerIcon"], "github");
        assert_eq!(plugin["interface"]["capabilities"], json!(["pull_requests", "issues"]));
    }

    #[test]
    fn parses_skills_list_response_scoped_and_sorted() {
        let parsed = super::parse_codex_skills_list_response(
            &json!({
                "result": {
                    "data": [{
                        "cwd": "/other",
                        "skills": [{"name": "other", "path": "/other/skill"}]
                    }, {
                        "cwd": "/work",
                        "skills": [{
                            "name": " beta ",
                            "path": " /work/skills/beta ",
                            "enabled": false,
                            "description": " Beta skill ",
                            "interface": {"displayName": " Beta "}
                        }, {
                            "name": "alpha",
                            "path": "/work/skills/alpha"
                        }, {
                            "name": "broken"
                        }]
                    }]
                }
            }),
            "/work",
        );
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0]["name"], "alpha");
        assert_eq!(parsed[1]["name"], "beta");
        assert_eq!(parsed[1]["enabled"], false);
        assert_eq!(parsed[1]["interface"]["displayName"], "Beta");

        let direct = super::parse_codex_skills_list_response(
            &json!({"result": {"skills": [{"name": "direct", "path": "/skills/direct"}]}}),
            "/missing",
        );
        assert_eq!(direct[0]["name"], "direct");
    }

    #[test]
    fn parses_plugin_read_response_detail() {
        let parsed = super::parse_codex_plugin_read_response(&json!({
            "result": {
                "plugin": {
                    "marketplaceName": " openai-curated ",
                    "marketplacePath": " /plugins/marketplace.json ",
                    "description": " Repository automation plugin. ",
                    "summary": {
                        "id": "plugin/github",
                        "name": "github",
                        "source": {"path": "/plugins/github"},
                        "installed": true,
                        "enabled": false,
                        "installPolicy": "AVAILABLE",
                        "authPolicy": "ON_INSTALL",
                        "interface": {"displayName": "GitHub"}
                    },
                    "skills": [{
                        "name": " review ",
                        "path": " /plugins/github/skills/review ",
                        "enabled": false,
                        "description": " Review pull requests ",
                        "scope": " project ",
                        "interface": {
                            "displayName": " Review ",
                            "shortDescription": " PR review "
                        },
                        "dependencies": {"requires": ["git"]}
                    }, {
                        "name": "broken"
                    }],
                    "apps": [{
                        "id": " app/github ",
                        "name": " GitHub App ",
                        "description": " GitHub integration ",
                        "installUrl": " https://example.com/install ",
                        "needsAuth": true
                    }],
                    "mcpServers": [" github ", " "]
                }
            }
        }))
        .expect("valid plugin detail");
        assert_eq!(parsed["marketplaceName"], "openai-curated");
        assert_eq!(parsed["marketplacePath"], "/plugins/marketplace.json");
        assert_eq!(parsed["description"], "Repository automation plugin.");
        assert_eq!(parsed["summary"]["interface"]["displayName"], "GitHub");
        assert_eq!(parsed["skills"][0]["name"], "review");
        assert_eq!(parsed["skills"][0]["enabled"], false);
        assert_eq!(parsed["skills"][0]["interface"]["shortDescription"], "PR review");
        assert_eq!(parsed["skills"][0]["dependencies"]["requires"], json!(["git"]));
        assert_eq!(parsed["apps"][0]["needsAuth"], true);
        assert_eq!(parsed["mcpServers"], json!(["github"]));
    }

    #[test]
    fn discovers_plugins_through_app_server_jsonrpc() {
        let python = ["python3", "python"].into_iter().find(|binary| {
            std::process::Command::new(binary)
                .arg("--version")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|status| status.success())
                .unwrap_or(false)
        });
        let Some(python) = python else {
            eprintln!("skipping: python unavailable");
            return;
        };
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let unique = format!(
            "synara-codex-plugin-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        );
        let home = std::env::temp_dir().join(unique);
        let work = home.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let capture = home.join("plugin-list-params.json");
        let capture_read = home.join("plugin-read-params.json");
        let capture_skills = home.join("skills-list-params.json");
        let capture_pids = home.join("process-pids.txt");
        let fake = home.join("fake-codex.py");
        let capture_literal = serde_json::to_string(&capture.to_string_lossy()).unwrap();
        let capture_read_literal = serde_json::to_string(&capture_read.to_string_lossy()).unwrap();
        let capture_skills_literal =
            serde_json::to_string(&capture_skills.to_string_lossy()).unwrap();
        let capture_pids_literal = serde_json::to_string(&capture_pids.to_string_lossy()).unwrap();
        let script = r#"import json, os, sys, time

CAPTURE = __CAPTURE__
CAPTURE_READ = __CAPTURE_READ__
CAPTURE_SKILLS = __CAPTURE_SKILLS__
CAPTURE_PIDS = __CAPTURE_PIDS__

with open(CAPTURE_PIDS, "a", encoding="utf-8") as fh:
    fh.write(str(os.getpid()) + chr(10))

def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except json.JSONDecodeError:
        continue
    method = msg.get("method")
    rid = msg.get("id")
    if method == "initialize" and rid is not None:
        time.sleep(0.25)
        emit({"jsonrpc": "2.0", "id": rid, "result": {"userAgent": "fake"}})
    elif method == "model/list" and rid is not None:
        emit({"jsonrpc": "2.0", "id": rid, "result": {"data": []}})
    elif method == "plugin/list" and rid is not None:
        with open(CAPTURE, "w", encoding="utf-8") as fh:
            json.dump(msg.get("params", {}), fh)
        emit({"jsonrpc": "2.0", "id": rid, "result": {
            "marketplaces": [{
                "name": "openai-curated",
                "path": "/plugins/marketplace.json",
                "plugins": [{
                    "id": "plugin/github",
                    "name": "github",
                    "source": {"path": "/plugins/github"},
                    "installed": True,
                    "enabled": True,
                    "installPolicy": "INSTALLED_BY_DEFAULT",
                    "authPolicy": "ON_USE",
                    "interface": {
                        "displayName": "GitHub",
                        "logo": "https://example.com/github-logo.png",
                        "composerIcon": "github"
                    }
                }]
            }],
            "marketplaceLoadErrors": [],
            "featuredPluginIds": []
        }})
    elif method == "skills/list" and rid is not None:
        with open(CAPTURE_SKILLS, "w", encoding="utf-8") as fh:
            json.dump(msg.get("params", {}), fh)
        emit({"jsonrpc": "2.0", "id": rid, "result": {
            "data": [{
                "cwd": msg.get("params", {}).get("cwds", [""])[0],
                "skills": [{
                    "name": "review",
                    "path": "/skills/review",
                    "enabled": True,
                    "description": "Review code",
                    "interface": {"displayName": "Review"}
                }]
            }]
        }})
    elif method == "plugin/read" and rid is not None:
        with open(CAPTURE_READ, "w", encoding="utf-8") as fh:
            json.dump(msg.get("params", {}), fh)
        emit({"jsonrpc": "2.0", "id": rid, "result": {
            "plugin": {
                "marketplaceName": "openai-curated",
                "marketplacePath": "/plugins/marketplace.json",
                "summary": {
                    "id": "plugin/github",
                    "name": "github",
                    "source": {"path": "/plugins/github"},
                    "installed": True,
                    "enabled": True,
                    "installPolicy": "INSTALLED_BY_DEFAULT",
                    "authPolicy": "ON_USE",
                    "interface": {"displayName": "GitHub"}
                },
                "skills": [{
                    "name": "review",
                    "path": "/plugins/github/skills/review",
                    "enabled": True,
                    "interface": {"displayName": "Review"}
                }],
                "apps": [],
                "mcpServers": ["github"]
            }
        }})
"#
        .replace("__CAPTURE_PIDS__", &capture_pids_literal)
        .replace("__CAPTURE__", &capture_literal)
        .replace("__CAPTURE_READ__", &capture_read_literal)
        .replace("__CAPTURE_SKILLS__", &capture_skills_literal);
        std::fs::write(&fake, script).unwrap();
        #[cfg(windows)]
        let launcher = {
            let launcher = home.join("fake-codex.cmd");
            std::fs::write(
                &launcher,
                format!("@echo off\r\n\"{python}\" \"{}\" %*\r\n", fake.display()),
            )
            .unwrap();
            launcher
        };
        #[cfg(not(windows))]
        let launcher = {
            use std::os::unix::fs::PermissionsExt;
            let launcher = home.join("fake-codex");
            std::fs::write(
                &launcher,
                format!("#!/bin/sh\nexec \"{python}\" \"{}\" \"$@\"\n", fake.display()),
            )
            .unwrap();
            let mut permissions = std::fs::metadata(&launcher).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&launcher, permissions).unwrap();
            launcher
        };
        let previous_cli = std::env::var_os("SYNARA_CODEX_CLI");
        unsafe {
            std::env::set_var("SYNARA_CODEX_CLI", &launcher);
        }
        let work_cwd = work.to_string_lossy().to_string();
        let mut plugin_jobs = Vec::new();
        for _ in 0..3 {
            let job_cwd = work_cwd.clone();
            plugin_jobs.push(std::thread::spawn(move || {
                super::discover_plugins(&job_cwd, None, None, true, true)
            }));
        }
        let mut plugin_results = Vec::new();
        for job in plugin_jobs {
            plugin_results.push(job.join().expect("plugin discovery thread should finish"));
        }
        let result = plugin_results
            .remove(0)
            .expect("first concurrent plugin/list should complete");
        for concurrent_result in plugin_results {
            concurrent_result.expect("concurrent plugin/list should complete");
        }
        let models_result = super::discover_models(&work.to_string_lossy(), None);
        let detail_result = super::read_plugin_detail(
            &work.to_string_lossy(),
            None,
            None,
            "/plugins/marketplace.json",
            "github",
        );
        let skills_result = super::discover_skills(&work.to_string_lossy(), None, None, true);
        let cached_plugins_result =
            super::discover_plugins(&work.to_string_lossy(), None, None, false, true);
        let cached_detail_result = super::read_plugin_detail(
            &work.to_string_lossy(),
            None,
            None,
            "/plugins/marketplace.json",
            "github",
        );
        let cached_skills_result =
            super::discover_skills(&work.to_string_lossy(), None, None, false);
        unsafe {
            match previous_cli {
                Some(value) => std::env::set_var("SYNARA_CODEX_CLI", value),
                None => std::env::remove_var("SYNARA_CODEX_CLI"),
            }
        }
        let detail = detail_result.expect("plugin/read should complete");
        let skills_result = skills_result.expect("skills/list should complete");
        assert_eq!(
            cached_plugins_result.expect("cached plugin/list should complete")["cached"],
            true
        );
        assert_eq!(
            cached_detail_result.expect("cached plugin/read should complete")["cached"],
            true
        );
        assert_eq!(
            cached_skills_result.expect("cached skills/list should complete")["cached"],
            true
        );
        assert_eq!(skills_result["source"], "codex-app-server");
        assert_eq!(skills_result["skills"][0]["name"], "review");
        assert_eq!(
            skills_result["skills"][0]["interface"]["displayName"],
            "Review"
        );
        assert_eq!(detail["source"], "codex-app-server");
        assert_eq!(detail["plugin"]["summary"]["name"], "github");
        assert_eq!(detail["plugin"]["skills"][0]["interface"]["displayName"], "Review");
        assert_eq!(detail["plugin"]["mcpServers"], json!(["github"]));
        let pids = std::fs::read_to_string(&capture_pids)
            .expect("fake process pids captured")
            .lines()
            .map(str::to_string)
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(pids.len(), 1, "discovery methods reuse one app-server");
        assert!(
            models_result
                .expect("model/list should complete")
                .is_empty()
        );
        assert_eq!(result["source"], "codex-app-server");
        assert_eq!(
            result["marketplaces"][0]["plugins"][0]["interface"]["logo"],
            "https://example.com/github-logo.png"
        );
        let params: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&capture).expect("plugin/list params captured"),
        )
        .unwrap();
        assert_eq!(params["cwds"][0], work.to_string_lossy().to_string());
        assert_eq!(params["forceRemoteSync"], true);
        let read_params: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&capture_read).expect("plugin/read params captured"),
        )
        .unwrap();
        assert_eq!(read_params["marketplacePath"], "/plugins/marketplace.json");
        assert_eq!(read_params["pluginName"], "github");
        let skills_params: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&capture_skills).expect("skills/list params captured"),
        )
        .unwrap();
        assert_eq!(skills_params["cwds"][0], work.to_string_lossy().to_string());
        assert_eq!(skills_params["forceReload"], true);
        let session_key = super::discovery_session_key(&work.to_string_lossy(), None);
        let active_session = super::DISCOVERY_APP_SERVERS
            .lock()
            .ok()
            .and_then(|mut sessions| sessions.remove(&session_key));
        if let Some(session) = active_session {
            super::kill_discovery_app_server(&session);
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// End-to-end verification of codex multi-agent mirroring: a fake `codex`
    /// app-server speaks just enough JSON-RPC to emit subAgentActivity items;
    /// the runner must mirror the subagent into a native child thread named
    /// after its task path.
    #[test]
    fn mirrors_subagent_activity_into_native_child_thread() {
        if std::process::Command::new("python3")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_err()
        {
            eprintln!("skipping: python3 unavailable");
            return;
        }
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let unique = format!(
            "synara-codex-subagent-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        );
        let home = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(home.join("userdata")).unwrap();
        let fake = home.join("fake-codex.py");
        std::fs::write(
            &fake,
            r#"#!/usr/bin/env python3
import json, sys

def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except json.JSONDecodeError:
        continue
    method = msg.get("method")
    rid = msg.get("id")
    if method == "initialize" and rid is not None:
        emit({"jsonrpc": "2.0", "id": rid, "result": {"userAgent": "fake"}})
    elif method == "model/list" and rid is not None:
        emit({"jsonrpc": "2.0", "id": rid, "result": {"data": []}})
    elif method in ("thread/start", "thread/resume") and rid is not None:
        emit({"jsonrpc": "2.0", "id": rid, "result": {"thread": {"id": "codex-thread-1"}}})
    elif method == "turn/start" and rid is not None:
        emit({"jsonrpc": "2.0", "id": rid, "result": {"turn": {"id": "turn-1"}}})
        emit({"jsonrpc": "2.0", "method": "item/started", "params": {"item": {
            "type": "subAgentActivity", "kind": "started",
            "agentThreadId": "agent-t-1", "agentPath": "/root/map-auth-flow"}}})
        emit({"jsonrpc": "2.0", "method": "item/agentMessage/delta", "params": {"delta": "root working "}})
        emit({"jsonrpc": "2.0", "method": "item/agentMessage/delta", "params": {"threadId": "agent-t-1", "delta": "child mapping the auth flow "}})
        emit({"jsonrpc": "2.0", "method": "item/completed", "params": {"item": {
            "type": "subAgentActivity", "kind": "completed",
            "agentThreadId": "agent-t-1", "agentPath": "/root/map-auth-flow"}}})
        emit({"jsonrpc": "2.0", "method": "turn/completed", "params": {}})
    elif rid is not None:
        emit({"jsonrpc": "2.0", "id": rid, "result": {}})
"#,
        )
        .unwrap();
        let wrapper = home.join("codex");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh
exec python3 '{}' \"$@\"
",
                fake.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let previous_home = std::env::var_os("SYNARA_HOME");
        let previous_cli = std::env::var_os("SYNARA_CODEX_CLI");
        unsafe {
            std::env::set_var("SYNARA_HOME", &home);
            std::env::set_var("SYNARA_CODEX_CLI", &wrapper);
        }

        let conn = crate::orchestration_engine::open_state_rw().unwrap();
        crate::migrations::run_pending(&conn).unwrap();
        conn.execute(
            "INSERT INTO projection_projects              (project_id, kind, title, workspace_root, scripts_json, created_at, updated_at)              VALUES ('proj-x', 'project', 'Test Project', '/tmp', '[]', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            [],
        )
        .unwrap();
        drop(conn);

        let mut cmd = serde_json::Map::new();
        cmd.insert("type".into(), serde_json::json!("thread.create"));
        cmd.insert(
            "commandId".into(),
            serde_json::json!(crate::orchestration_engine::uuid_v4()),
        );
        cmd.insert("threadId".into(), serde_json::json!("codex-parent-1"));
        cmd.insert("projectId".into(), serde_json::json!("proj-x"));
        cmd.insert("title".into(), serde_json::json!("Codex parent"));
        cmd.insert(
            "createdAt".into(),
            serde_json::json!("2026-01-01T00:00:01.000Z"),
        );
        crate::orchestration_engine::thread_create(&cmd).unwrap();

        super::start_turn(
            "codex-parent-1".to_string(),
            crate::orchestration_engine::uuid_v4(),
            "spawn a subagent".to_string(),
            "/tmp".to_string(),
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut child_found = None;
        while std::time::Instant::now() < deadline {
            if let Ok(c) = crate::orchestration_engine::open_state_rw() {
                let row: Option<(String, String)> = c
                    .query_row(
                        "SELECT thread_id, title FROM projection_threads                          WHERE parent_thread_id = 'codex-parent-1'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .ok();
                if row.is_some() {
                    child_found = row;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        let (child_tid, child_title) = match child_found {
            Some(row) => row,
            None => panic!("codex subagent child thread never materialized"),
        };
        assert_eq!(child_title, "map-auth-flow");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut child_text = String::new();
        let mut parent_completed = false;
        while std::time::Instant::now() < deadline {
            if let Ok(c) = crate::orchestration_engine::open_state_rw() {
                parent_completed = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM projection_turns WHERE thread_id = 'codex-parent-1' AND state = 'completed')",
                    [],
                    |row| row.get(0),
                ).unwrap();
                let text: Option<String> = c
                    .query_row(
                        "SELECT text FROM projection_thread_messages                          WHERE thread_id = ?1 AND role = 'assistant' ORDER BY created_at DESC LIMIT 1",
                        rusqlite::params![child_tid],
                        |r| r.get(0),
                    )
                    .ok();
                if let Some(t) = text {
                    if parent_completed && t.contains("completed") {
                        child_text = t;
                        break;
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        assert!(parent_completed, "the parent must settle while app-server is still open");
        assert!(
            child_text.contains("Subagent started: map-auth-flow"),
            "missing start line: {child_text:?}"
        );
        assert!(
            child_text.contains("Subagent completed"),
            "missing completion line: {child_text:?}"
        );
        assert!(
            child_text.contains("child mapping the auth flow"),
            "child content not routed into child transcript: {child_text:?}"
        );
        // And the root transcript must not absorb the child's content.
        if let Ok(c) = crate::orchestration_engine::open_state_rw() {
            let root_text: String = c
                .query_row(
                    "SELECT COALESCE(text, '') FROM projection_thread_messages                      WHERE thread_id = 'codex-parent-1' AND role = 'assistant' ORDER BY created_at DESC LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or_default();
            assert!(
                !root_text.contains("child mapping the auth flow"),
                "child content leaked into root transcript: {root_text:?}"
            );
        }
        super::drop_thread_resources("codex-parent-1");
        for (key, value) in [("SYNARA_HOME", previous_home), ("SYNARA_CODEX_CLI", previous_cli)] {
            unsafe {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn runtime_overrides_map_full_access() {
        let v = super::runtime_overrides("full-access");
        assert_eq!(v["approvalPolicy"], "never");
        assert_eq!(v["sandbox"], "danger-full-access");
        let g = super::runtime_overrides("approval-required");
        assert_eq!(g["approvalPolicy"], "on-request");
    }

    #[test]
    fn permission_approval_payload_derives_profile_and_redacts_credentials() {
        let payload = super::codex_approval_request_payload(
            "request-1",
            "item/permissions/requestApproval",
            "permissions",
            "Needs package metadata",
            &json!({
                "reason": "Needs network access",
                "permissions": {
                    "network": {"enabled": true},
                    "fileSystem": {"read": ["/tmp/example"]},
                },
                "api_key": "sk-live-secret",
            }),
        );
        assert_eq!(payload["requestType"], "permissions_approval");
        assert_eq!(
            payload["permissionProfile"],
            json!({
                "network": {"enabled": true},
                "fileSystem": {"read": ["/tmp/example"]},
            })
        );
        assert_eq!(payload["providerPayload"]["api_key"], "[redacted]");
        assert!(!payload.to_string().contains("sk-live-secret"));

        let command = super::codex_approval_request_payload(
            "request-2",
            "item/commandExecution/requestApproval",
            "command",
            "Run tests",
            &json!({"command": "cargo test", "permissions": {"network": {"enabled": true}}}),
        );
        assert_eq!(command["requestType"], "command_execution_approval");
        assert_eq!(command["detail"], "cargo test");
        assert!(command.get("permissionProfile").is_none());
    }

    #[test]
    fn mcp_tool_approval_payload_shapes_presentation_and_session_policy() {
        let advertised = super::codex_approval_request_payload(
            "request-3",
            "mcpServer/elicitation/request",
            "tool",
            "mcp__synara__computer_launch_app",
            &json!({
                "message": "Allow Synara to launch the calculator?",
                "_meta": {
                    "codex_approval_kind": "mcp_tool_call",
                    "persist": ["session"],
                    "tool_name": "computer_launch_app",
                    "tool_title": "Open Calculator",
                    "tool_params_display": [
                        {"name": "app", "value": "kcalc", "display_name": "app"}
                    ]
                }
            }),
        );
        assert_eq!(advertised["requestType"], "tool_approval");
        assert_eq!(advertised["requestKind"], "tool");
        assert_eq!(advertised["detail"], "Allow Synara to launch the calculator?");
        assert_eq!(advertised["title"], "Open Calculator");
        assert_eq!(advertised["toolName"], "computer_launch_app");
        assert_eq!(
            advertised["toolParamsDisplay"],
            json!([{"display_name": "app", "name": "app", "value": "kcalc"}])
        );
        assert!(advertised.get("sessionApprovalAvailable").is_none());

        let unadvertised = super::codex_approval_request_payload(
            "request-4",
            "mcpServer/elicitation/request",
            "tool",
            "mcp__synara__computer_launch_app",
            &json!({
                "message": "Allow Synara to launch the calculator?",
                "_meta": {
                    "codex_approval_kind": "mcp_tool_call",
                    "persist": ["turn"],
                    "tool_name": "computer_launch_app"
                }
            }),
        );
        assert_eq!(unadvertised["sessionApprovalAvailable"], false);
        assert!(unadvertised.get("toolParamsDisplay").is_none());
    }

    fn assistant_delivery_test_conn() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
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

    fn assistant_delivery_test_payloads(conn: &rusqlite::Connection) -> Vec<serde_json::Value> {
        let mut statement = conn
            .prepare(
                "SELECT payload_json FROM orchestration_events \
                 WHERE event_type = 'thread.message-sent' ORDER BY sequence",
            )
            .unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|raw| serde_json::from_str(&raw.unwrap()).unwrap())
            .collect()
    }

    fn assistant_delivery_test_row(
        conn: &rusqlite::Connection,
        message_id: &str,
    ) -> Option<(String, i64)> {
        conn.query_row(
            "SELECT text, is_streaming FROM projection_thread_messages \
             WHERE thread_id = 'thread' AND message_id = ?1",
            rusqlite::params![message_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok()
    }

    #[test]
    fn classifies_codex_item_types_and_row_making_events() {
        assert_eq!(super::codex_canonical_item_type("agentMessage"), "assistant_message");
        assert_eq!(
            super::codex_canonical_item_type("commandExecution"),
            "command_execution"
        );
        assert_eq!(super::codex_canonical_item_type("mcpToolCall"), "mcp_tool_call");
        assert_eq!(
            super::codex_canonical_item_type("subAgentActivity"),
            "collab_agent_tool_call"
        );
        assert_eq!(
            super::codex_canonical_item_type("image_generation_call"),
            "image_generation"
        );
        assert_eq!(
            super::codex_canonical_item_type("contextCompaction"),
            "context_compaction"
        );
        assert_eq!(super::codex_canonical_item_type("reasoning"), "reasoning");
        assert_eq!(super::codex_canonical_item_type("unknownThing"), "unknown");

        assert!(super::codex_is_row_making_event(
            "item/started",
            &json!({"item": {"type": "commandExecution"}})
        ));
        assert!(super::codex_is_row_making_event(
            "item/updated",
            &json!({"item": {"type": "contextCompaction"}})
        ));
        assert!(super::codex_is_row_making_event(
            "item/commandExecution/outputDelta",
            &json!({})
        ));
        assert!(super::codex_is_row_making_event(
            "item/tool/requestUserInput/answered",
            &json!({})
        ));
        assert!(!super::codex_is_row_making_event(
            "item/updated",
            &json!({"item": {"type": "unknown"}})
        ));
        assert!(!super::codex_is_row_making_event(
            "item/updated",
            &json!({"item": {"type": "agentMessage"}})
        ));
    }

    #[test]
    fn extracts_codex_completion_text_from_items() {
        assert_eq!(
            super::codex_assistant_completion_text(&json!({
                "item": {"type": "agentMessage", "text": " Done. "}
            })),
            Some("Done.".to_string())
        );
        assert_eq!(
            super::codex_assistant_completion_text(&json!({
                "item": {"type": "agentMessage", "content": [
                    {"text": " First "},
                    {"type": "output_text", "text": "Second"},
                    {"text": " "}
                ]}
            })),
            Some("First\n\nSecond".to_string())
        );
        assert_eq!(
            super::codex_assistant_completion_text(&json!({
                "item": {"type": "agentMessage", "text": "   "}
            })),
            None
        );
    }

    #[test]
    fn turn_start_delivery_mode_reads_original_turn_request() {
        let conn = assistant_delivery_test_conn();
        conn.execute(
            "INSERT INTO orchestration_events \
             (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, \
              actor_kind, payload_json, metadata_json) \
             VALUES ('e1', 'thread', 'thread', 1, 'thread.turn-start-requested', 'now', \
                     'client', ?1, '{}')",
            rusqlite::params![json!({
                "messageId": "msg-buffered",
                "assistantDeliveryMode": "buffered"
            })
            .to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_events \
             (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, \
              actor_kind, payload_json, metadata_json) \
             VALUES ('e2', 'thread', 'thread', 2, 'thread.turn-start-requested', 'now', \
                     'client', ?1, '{}')",
            rusqlite::params![json!({"messageId": "msg-default"}).to_string()],
        )
        .unwrap();
        assert_eq!(
            super::turn_start_delivery_mode(&conn, "thread", "msg-buffered"),
            "buffered"
        );
        assert_eq!(
            super::turn_start_delivery_mode(&conn, "thread", "msg-default"),
            "streaming"
        );
    }

    #[test]
    fn codex_buffered_delivery_splits_at_tool_and_user_input_rows() {
        let conn = assistant_delivery_test_conn();
        let tracker =
            crate::acp_runner::AssistantTextTracker::new(true, "thread", "msg", "turn");
        let mut completion_text = None;
        super::apply_codex_assistant_runtime_event(
            &conn,
            &tracker,
            &mut completion_text,
            "item/agentMessage/delta",
            &json!({"delta": "Plan: "}),
            101,
            false,
        );
        super::apply_codex_assistant_runtime_event(
            &conn,
            &tracker,
            &mut completion_text,
            "item/agentMessage/delta",
            &json!({"delta": "scan files."}),
            102,
            false,
        );
        tracker.flush_pending_with_conn(&conn);
        assert!(assistant_delivery_test_row(&conn, "msg").is_none());
        assert!(assistant_delivery_test_payloads(&conn).is_empty());

        super::apply_codex_assistant_runtime_event(
            &conn,
            &tracker,
            &mut completion_text,
            "item/started",
            &json!({"item": {"type": "commandExecution", "id": "cmd-1"}}),
            103,
            false,
        );
        super::apply_codex_assistant_runtime_event(
            &conn,
            &tracker,
            &mut completion_text,
            "item/agentMessage/delta",
            &json!({"delta": "Found: "}),
            104,
            false,
        );
        super::apply_codex_assistant_runtime_event(
            &conn,
            &tracker,
            &mut completion_text,
            "item/tool/requestUserInput/answered",
            &json!({}),
            105,
            false,
        );
        super::apply_codex_assistant_runtime_event(
            &conn,
            &tracker,
            &mut completion_text,
            "item/agentMessage/delta",
            &json!({"delta": "a.ts"}),
            106,
            false,
        );
        super::apply_codex_assistant_runtime_event(
            &conn,
            &tracker,
            &mut completion_text,
            "item/completed",
            &json!({"item": {"type": "agentMessage", "text": "Ignored fallback"}}),
            107,
            false,
        );
        super::apply_codex_assistant_runtime_event(
            &conn,
            &tracker,
            &mut completion_text,
            "item/started",
            &json!({"item": {"type": "commandExecution"}}),
            108,
            true,
        );
        assert!(
            assistant_delivery_test_payloads(&conn).is_empty(),
            "buffered delivery holds text until completion"
        );

        assert!(
            super::finish_codex_assistant_message(
                &conn,
                &tracker,
                completion_text.as_deref(),
                "thread",
                "msg",
                &std::env::temp_dir(),
            )
            .unwrap()
        );
        let payloads = assistant_delivery_test_payloads(&conn);
        assert_eq!(payloads.len(), 4);
        assert_eq!(payloads[0]["text"], "Plan: scan files.");
        assert_eq!(payloads[0]["segmentSequence"], 101);
        assert!(payloads[0]["segmentStartedAt"].is_string());
        assert_eq!(payloads[1]["text"], "Found: ");
        assert_eq!(payloads[1]["segmentSequence"], 104);
        assert!(payloads[1]["segmentStartedAt"].is_string());
        assert_eq!(payloads[2]["text"], "a.ts");
        assert_eq!(payloads[2]["segmentSequence"], 106);
        assert!(payloads[2]["segmentStartedAt"].is_string());
        assert_eq!(payloads[3]["streaming"], false);
        assert_eq!(payloads[3]["text"], "Plan: scan files.Found: a.ts");
        assert_eq!(
            assistant_delivery_test_row(&conn, "msg").unwrap(),
            ("Plan: scan files.Found: a.ts".to_string(), 0)
        );
    }

    #[test]
    fn codex_buffered_delivery_uses_completion_text_when_no_deltas_arrive() {
        let conn = assistant_delivery_test_conn();
        let tracker =
            crate::acp_runner::AssistantTextTracker::new(true, "thread", "msg", "turn");
        let mut completion_text = None;
        super::apply_codex_assistant_runtime_event(
            &conn,
            &tracker,
            &mut completion_text,
            "item/completed",
            &json!({"item": {"type": "agentMessage", "text": "Completed answer"}}),
            201,
            false,
        );
        assert!(
            super::finish_codex_assistant_message(
                &conn,
                &tracker,
                completion_text.as_deref(),
                "thread",
                "msg",
                &std::env::temp_dir(),
            )
            .unwrap()
        );
        let payloads = assistant_delivery_test_payloads(&conn);
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0]["text"], "Completed answer");
        assert!(payloads[0].get("segmentStartedAt").is_none());
        assert_eq!(payloads[1]["streaming"], false);
        assert_eq!(payloads[1]["text"], "Completed answer");
        assert_eq!(
            assistant_delivery_test_row(&conn, "msg").unwrap(),
            ("Completed answer".to_string(), 0)
        );
    }

    #[test]
    fn codex_streaming_delivery_does_not_duplicate_completion_fallback() {
        let conn = assistant_delivery_test_conn();
        let tracker =
            crate::acp_runner::AssistantTextTracker::new(false, "thread", "msg", "turn");
        let mut completion_text = None;
        super::apply_codex_assistant_runtime_event(
            &conn,
            &tracker,
            &mut completion_text,
            "item/agentMessage/delta",
            &json!({"delta": "Live answer"}),
            301,
            false,
        );
        tracker.flush_pending_with_conn(&conn);
        assert_eq!(
            assistant_delivery_test_row(&conn, "msg").unwrap(),
            ("Live answer".to_string(), 1)
        );
        super::apply_codex_assistant_runtime_event(
            &conn,
            &tracker,
            &mut completion_text,
            "item/completed",
            &json!({"item": {"type": "agentMessage", "text": "Live answer"}}),
            302,
            false,
        );
        assert!(
            super::finish_codex_assistant_message(
                &conn,
                &tracker,
                completion_text.as_deref(),
                "thread",
                "msg",
                &std::env::temp_dir(),
            )
            .unwrap()
        );
        let payloads = assistant_delivery_test_payloads(&conn);
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0]["text"], "Live answer");
        assert_eq!(payloads[0]["streaming"], true);
        assert_eq!(payloads[1]["text"], "Live answer");
        assert_eq!(payloads[1]["streaming"], false);
        assert_eq!(
            assistant_delivery_test_row(&conn, "msg").unwrap(),
            ("Live answer".to_string(), 0)
        );
    }

    #[test]
    fn codex_buffered_delivery_spills_at_24k_utf16_units() {
        let conn = assistant_delivery_test_conn();
        let attachments_dir = std::env::temp_dir();
        let emoji = "🙂".repeat(12_000);
        assert_eq!(emoji.encode_utf16().count(), 24_000);

        let within_cap =
            crate::acp_runner::AssistantTextTracker::new(true, "thread", "fits", "turn");
        let mut completion_text = None;
        super::apply_codex_assistant_runtime_event(
            &conn,
            &within_cap,
            &mut completion_text,
            "item/agentMessage/delta",
            &json!({"delta": emoji}),
            401,
            false,
        );
        within_cap.flush_pending_with_conn(&conn);
        assert!(
            super::finish_codex_assistant_message(
                &conn,
                &within_cap,
                completion_text.as_deref(),
                "thread",
                "fits",
                &attachments_dir,
            )
            .unwrap()
        );
        let within_payloads = assistant_delivery_test_payloads(&conn);
        assert_eq!(within_payloads.len(), 2);
        assert!(within_payloads[0]["segmentStartedAt"].is_string());
        assert_eq!(within_payloads[0]["segmentSequence"], 401);
        assert_eq!(within_payloads[1]["text"], emoji);

        let oversized_conn = assistant_delivery_test_conn();
        let over_cap =
            crate::acp_runner::AssistantTextTracker::new(true, "thread", "spilled", "turn");
        let mut completion_text = None;
        super::apply_codex_assistant_runtime_event(
            &oversized_conn,
            &over_cap,
            &mut completion_text,
            "item/agentMessage/delta",
            &json!({"delta": format!("{emoji}x")}),
            402,
            false,
        );
        over_cap.flush_pending_with_conn(&oversized_conn);
        let spilled_payloads = assistant_delivery_test_payloads(&oversized_conn);
        assert_eq!(spilled_payloads.len(), 1, "spill flushes immediately");
        assert!(spilled_payloads[0].get("segmentStartedAt").is_none());
        assert_eq!(
            spilled_payloads[0]["text"].as_str().unwrap().encode_utf16().count(),
            24_001
        );
        assert!(
            super::finish_codex_assistant_message(
                &oversized_conn,
                &over_cap,
                completion_text.as_deref(),
                "thread",
                "spilled",
                &attachments_dir,
            )
            .unwrap()
        );
        let spilled_payloads = assistant_delivery_test_payloads(&oversized_conn);
        assert_eq!(spilled_payloads.len(), 2);
        assert_eq!(spilled_payloads[1]["streaming"], false);
        assert_eq!(
            assistant_delivery_test_row(&oversized_conn, "spilled").unwrap(),
            (format!("{emoji}x"), 0)
        );
    }

    #[test]
    fn codex_buffered_late_text_finalizes_after_terminal_without_duplicates() {
        let conn = assistant_delivery_test_conn();
        let attachments_dir = std::env::temp_dir();
        let tracker =
            crate::acp_runner::AssistantTextTracker::new(true, "thread", "late-buffered", "turn");
        let mut completion_text = None;
        super::apply_codex_assistant_runtime_event(
            &conn,
            &tracker,
            &mut completion_text,
            "item/agentMessage/delta",
            &json!({"delta": "Answer."}),
            601,
            false,
        );
        tracker.flush_pending_with_conn(&conn);
        assert!(
            super::finish_codex_assistant_message(
                &conn,
                &tracker,
                completion_text.as_deref(),
                "thread",
                "late-buffered",
                &attachments_dir,
            )
            .unwrap()
        );
        assert_eq!(assistant_delivery_test_payloads(&conn).len(), 2);
        assert_eq!(
            assistant_delivery_test_row(&conn, "late-buffered").unwrap(),
            ("Answer.".to_string(), 0)
        );

        // A late delta after the terminal event stays held for buffered delivery.
        completion_text = None;
        super::apply_codex_assistant_runtime_event(
            &conn,
            &tracker,
            &mut completion_text,
            "item/agentMessage/delta",
            &json!({"delta": " Tail."}),
            602,
            false,
        );
        tracker.flush_pending_with_conn(&conn);
        assert_eq!(assistant_delivery_test_payloads(&conn).len(), 2);
        assert_eq!(
            assistant_delivery_test_row(&conn, "late-buffered").unwrap(),
            ("Answer.".to_string(), 0)
        );

        // A late item completion claims and settles the held text.
        super::apply_codex_assistant_runtime_event(
            &conn,
            &tracker,
            &mut completion_text,
            "item/completed",
            &json!({"item": {"type": "agentMessage", "text": "Ignored fallback"}}),
            603,
            false,
        );
        assert!(
            super::finish_codex_assistant_message(
                &conn,
                &tracker,
                completion_text.as_deref(),
                "thread",
                "late-buffered",
                &attachments_dir,
            )
            .unwrap()
        );
        let payloads = assistant_delivery_test_payloads(&conn);
        assert_eq!(payloads.len(), 4);
        assert_eq!(payloads[2]["text"], " Tail.");
        assert_eq!(payloads[2]["streaming"], true);
        assert!(payloads[2]["segmentStartedAt"].is_string());
        assert_eq!(payloads[3]["text"], "Answer. Tail.");
        assert_eq!(payloads[3]["streaming"], false);
        assert_eq!(
            assistant_delivery_test_row(&conn, "late-buffered").unwrap(),
            ("Answer. Tail.".to_string(), 0)
        );

        // Repeating finalization emits nothing further.
        assert!(
            !super::finish_codex_assistant_message(
                &conn,
                &tracker,
                completion_text.as_deref(),
                "thread",
                "late-buffered",
                &attachments_dir,
            )
            .unwrap()
        );
        assert_eq!(assistant_delivery_test_payloads(&conn).len(), 4);
    }

    #[test]
    fn codex_late_streaming_delta_keeps_settled_row() {
        let conn = assistant_delivery_test_conn();
        let attachments_dir = std::env::temp_dir();
        let tracker =
            crate::acp_runner::AssistantTextTracker::new(false, "thread", "late-streamed", "turn");
        let mut completion_text = None;
        super::apply_codex_assistant_runtime_event(
            &conn,
            &tracker,
            &mut completion_text,
            "item/agentMessage/delta",
            &json!({"delta": "Answer."}),
            611,
            false,
        );
        tracker.flush_pending_with_conn(&conn);
        assert!(
            super::finish_codex_assistant_message(
                &conn,
                &tracker,
                completion_text.as_deref(),
                "thread",
                "late-streamed",
                &attachments_dir,
            )
            .unwrap()
        );
        assert_eq!(assistant_delivery_test_payloads(&conn).len(), 2);

        super::apply_codex_assistant_runtime_event(
            &conn,
            &tracker,
            &mut completion_text,
            "item/agentMessage/delta",
            &json!({"delta": " Tail."}),
            612,
            false,
        );
        tracker.flush_pending_with_conn(&conn);
        let payloads = assistant_delivery_test_payloads(&conn);
        assert_eq!(payloads.len(), 3);
        assert_eq!(payloads[2]["text"], "Answer. Tail.");
        assert_eq!(payloads[2]["streaming"], false);
        assert_eq!(
            assistant_delivery_test_row(&conn, "late-streamed").unwrap(),
            ("Answer. Tail.".to_string(), 0)
        );
    }

    #[test]
    fn codex_late_registry_routes_matching_turn_and_settles_on_boundary() {
        let conn = assistant_delivery_test_conn();
        let attachments_dir = std::env::temp_dir();
        let key = "codex-late-registry-test";
        let tracker = std::sync::Arc::new(crate::acp_runner::AssistantTextTracker::new(
            true, "thread", "late-registry", "turn",
        ));
        let mut completion_text = None;
        super::apply_codex_assistant_runtime_event(
            &conn,
            &tracker,
            &mut completion_text,
            "item/agentMessage/delta",
            &json!({"delta": "Answer."}),
            621,
            false,
        );
        tracker.flush_pending_with_conn(&conn);
        assert!(
            super::finish_codex_assistant_message(
                &conn,
                &tracker,
                completion_text.as_deref(),
                "thread",
                "late-registry",
                &attachments_dir,
            )
            .unwrap()
        );
        super::register_late_codex_assistant(
            key,
            "provider-turn-1",
            "provider-thread-1",
            tracker.clone(),
            None,
            std::sync::Arc::new(super::CodexReasoningTracker::new("thread", "turn")),
            "completed",
        );

        // A foreign turn id is rejected and leaves the row untouched.
        assert!(
            !super::try_apply_codex_late_runtime_event(
                &conn,
                key,
                "item/agentMessage/delta",
                &json!({"turnId": "provider-turn-other", "delta": "Wrong."}),
                622,
            )
            .unwrap()
        );
        assert_eq!(assistant_delivery_test_payloads(&conn).len(), 2);

        // The matching turn buffers late text; a late item completion claims it.
        assert!(
            super::try_apply_codex_late_runtime_event(
                &conn,
                key,
                "item/agentMessage/delta",
                &json!({"turnId": "provider-turn-1", "delta": " Tail."}),
                623,
            )
            .unwrap()
        );
        assert_eq!(assistant_delivery_test_payloads(&conn).len(), 2);
        assert!(
            super::try_apply_codex_late_runtime_event(
                &conn,
                key,
                "item/completed",
                &json!({"turnId": "provider-turn-1", "item": {"type": "agentMessage"}}),
                624,
            )
            .unwrap()
        );
        let payloads = assistant_delivery_test_payloads(&conn);
        assert_eq!(payloads.len(), 4);
        assert_eq!(payloads[3]["text"], "Answer. Tail.");
        assert_eq!(
            assistant_delivery_test_row(&conn, "late-registry").unwrap(),
            ("Answer. Tail.".to_string(), 0)
        );

        // Later late text is held until the next lifecycle boundary settles it.
        assert!(
            super::try_apply_codex_late_runtime_event(
                &conn,
                key,
                "item/agentMessage/delta",
                &json!({"turnId": "provider-turn-1", "delta": " More."}),
                625,
            )
            .unwrap()
        );
        assert_eq!(assistant_delivery_test_payloads(&conn).len(), 4);
        assert!(
            super::settle_late_codex_assistants_for_thread(&conn, key, &attachments_dir).unwrap()
        );
        let payloads = assistant_delivery_test_payloads(&conn);
        assert_eq!(payloads.len(), 6);
        assert_eq!(payloads[5]["text"], "Answer. Tail. More.");
        assert_eq!(payloads[5]["streaming"], false);
        assert_eq!(
            assistant_delivery_test_row(&conn, "late-registry").unwrap(),
            ("Answer. Tail. More.".to_string(), 0)
        );
        // Settling again is a no-op.
        assert!(
            !super::settle_late_codex_assistants_for_thread(&conn, key, &attachments_dir).unwrap()
        );
        assert_eq!(assistant_delivery_test_payloads(&conn).len(), 6);
        super::clear_late_codex_assistants_for_thread(key);
    }

    fn reasoning_activity_row(
        conn: &rusqlite::Connection,
        activity_id: &str,
    ) -> Option<(serde_json::Value, String, i64)> {
        conn.query_row(
            "SELECT payload_json, created_at, sequence FROM projection_thread_activities \
             WHERE activity_id = ?1",
            rusqlite::params![activity_id],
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

    fn activity_event_count(conn: &rusqlite::Connection) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM orchestration_events \
             WHERE event_type = 'thread.activity-appended'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn codex_reasoning_buffers_summary_until_item_completion() {
        let conn = assistant_delivery_test_conn();
        let reasoning = super::CodexReasoningTracker::new("thread", "turn");
        super::apply_codex_reasoning_runtime_event(
            &conn,
            &reasoning,
            "item/reasoning/summaryTextDelta",
            &json!({"itemId": "reasoning-1", "summaryIndex": 0, "delta": "**Inspect"}),
        )
        .unwrap();
        super::apply_codex_reasoning_runtime_event(
            &conn,
            &reasoning,
            "item/reasoning/summaryTextDelta",
            &json!({"itemId": "reasoning-1", "summaryIndex": 0, "delta": " the protocol**\n\n<!-- -->"}),
        )
        .unwrap();
        super::apply_codex_reasoning_runtime_event(
            &conn,
            &reasoning,
            "item/reasoning/summaryTextDelta",
            &json!({"itemId": "reasoning-1", "summaryIndex": 1, "delta": "**Update the adapter**\n\n<!-- -->"}),
        )
        .unwrap();
        assert_eq!(activity_event_count(&conn), 0);
        assert!(reasoning_activity_row(&conn, "reasoning-thread-turn-reasoning-1").is_none());
        // Raw reasoning content is not user-visible for Codex.
        assert!(
            !super::apply_codex_reasoning_runtime_event(
                &conn,
                &reasoning,
                "item/reasoning/textDelta",
                &json!({"itemId": "reasoning-1", "delta": "hidden"}),
            )
            .unwrap()
        );

        assert!(
            super::apply_codex_reasoning_runtime_event(
                &conn,
                &reasoning,
                "item/completed",
                &json!({"item": {"id": "reasoning-1", "type": "reasoning", "status": "completed"}}),
            )
            .unwrap()
        );
        let (payload, _, _) =
            reasoning_activity_row(&conn, "reasoning-thread-turn-reasoning-1").unwrap();
        assert_eq!(payload["status"], "completed");
        assert_eq!(
            payload["detail"],
            "**Inspect the protocol**\n\n<!-- -->\n\n**Update the adapter**\n\n<!-- -->"
        );
        assert_eq!(activity_event_count(&conn), 1);

        // Repeating the completed snapshot emits no duplicate activity event.
        super::apply_codex_reasoning_runtime_event(
            &conn,
            &reasoning,
            "item/completed",
            &json!({"item": {"id": "reasoning-1", "type": "reasoning", "status": "completed"}}),
        )
        .unwrap();
        assert_eq!(activity_event_count(&conn), 1);
    }

    #[test]
    fn codex_late_reasoning_held_until_boundary_refines_without_duplicate_rows() {
        let conn = assistant_delivery_test_conn();
        let attachments_dir = std::env::temp_dir();
        let reasoning = std::sync::Arc::new(super::CodexReasoningTracker::new("thread", "turn"));
        super::apply_codex_reasoning_runtime_event(
            &conn,
            &reasoning,
            "item/reasoning/summaryTextDelta",
            &json!({"itemId": "reasoning-1", "summaryIndex": 0, "delta": "Initial"}),
        )
        .unwrap();
        super::apply_codex_reasoning_runtime_event(
            &conn,
            &reasoning,
            "item/completed",
            &json!({"item": {"id": "reasoning-1", "type": "reasoning", "status": "completed"}}),
        )
        .unwrap();
        let events_before_late = activity_event_count(&conn);
        let initial = reasoning_activity_row(&conn, "reasoning-thread-turn-reasoning-1").unwrap();
        assert_eq!(initial.0["detail"], "Initial");

        let key = "codex-late-reasoning-test";
        let tracker = std::sync::Arc::new(crate::acp_runner::AssistantTextTracker::new(
            false, "thread", "late-reasoning", "turn",
        ));
        super::register_late_codex_assistant(
            key,
            "provider-turn-1",
            "provider-thread-1",
            tracker,
            None,
            reasoning.clone(),
            "completed",
        );

        // A late summary delta after the terminal event stays held.
        assert!(
            super::try_apply_codex_late_runtime_event(
                &conn,
                key,
                "item/reasoning/summaryTextDelta",
                &json!({"turnId": "provider-turn-1", "itemId": "reasoning-1", "summaryIndex": 0, "delta": " Late"}),
                611,
            )
            .unwrap()
        );
        assert_eq!(activity_event_count(&conn), events_before_late);
        assert_eq!(
            reasoning_activity_row(&conn, "reasoning-thread-turn-reasoning-1").unwrap(),
            initial
        );

        // A late item completion claims the held delta and refines the row.
        assert!(
            super::try_apply_codex_late_runtime_event(
                &conn,
                key,
                "item/completed",
                &json!({"turnId": "provider-turn-1", "item": {"id": "reasoning-1", "type": "reasoning", "status": "completed"}}),
                612,
            )
            .unwrap()
        );
        assert_eq!(activity_event_count(&conn), events_before_late + 1);
        let refined = reasoning_activity_row(&conn, "reasoning-thread-turn-reasoning-1").unwrap();
        assert_eq!(refined.0["detail"], "Late");
        assert_eq!(refined.1, initial.1);
        assert_eq!(refined.2, initial.2);

        // Failure is final even against a late completion.
        assert!(
            reasoning
                .upsert_item(&conn, "reasoning-2", "Broken", "failed")
                .unwrap()
        );
        let events_before_failed_late = activity_event_count(&conn);
        assert!(
            super::try_apply_codex_late_runtime_event(
                &conn,
                key,
                "item/completed",
                &json!({"turnId": "provider-turn-1", "item": {
                    "id": "reasoning-2", "type": "reasoning", "status": "completed",
                    "summary": "Recovered"
                }}),
                613,
            )
            .unwrap()
        );
        assert_eq!(activity_event_count(&conn), events_before_failed_late);
        assert_eq!(
            reasoning_activity_row(&conn, "reasoning-thread-turn-reasoning-2")
                .unwrap()
                .0["detail"],
            "Broken"
        );

        // Held late summary text settles once at the next lifecycle boundary.
        assert!(
            super::try_apply_codex_late_runtime_event(
                &conn,
                key,
                "item/reasoning/summaryTextDelta",
                &json!({"turnId": "provider-turn-1", "itemId": "reasoning-3", "summaryIndex": 0, "delta": "Held boundary"}),
                614,
            )
            .unwrap()
        );
        assert!(super::settle_late_codex_assistants_for_thread(&conn, key, &attachments_dir).unwrap());
        let settled = reasoning_activity_row(&conn, "reasoning-thread-turn-reasoning-3").unwrap();
        assert_eq!(settled.0["status"], "completed");
        assert_eq!(settled.0["detail"], "Held boundary");
        let events_after_settle = activity_event_count(&conn);
        assert!(!super::settle_late_codex_assistants_for_thread(&conn, key, &attachments_dir).unwrap());
        assert_eq!(activity_event_count(&conn), events_after_settle);
        super::clear_late_codex_assistants_for_thread(key);
    }

    fn context_window_rows(
        conn: &rusqlite::Connection,
        thread_id: &str,
    ) -> Vec<(Option<String>, serde_json::Value)> {
        let mut statement = conn
            .prepare(
                "SELECT turn_id, payload_json FROM projection_thread_activities \
                 WHERE thread_id = ?1 AND kind = 'context-window.updated' \
                 ORDER BY sequence, rowid",
            )
            .unwrap();
        statement
            .query_map(rusqlite::params![thread_id], |row| {
                let raw: String = row.get(1)?;
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    serde_json::from_str(&raw).unwrap(),
                ))
            })
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    }

    fn event_count(conn: &rusqlite::Connection, event_type: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM orchestration_events WHERE event_type = ?1",
            rusqlite::params![event_type],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn codex_token_usage_normalization_matches_upstream_snapshot() {
        let camel = super::normalize_codex_token_usage(&json!({
            "total": {
                "inputTokens": 11_833,
                "cachedInputTokens": 3456,
                "cacheWriteInputTokens": 500,
                "outputTokens": 6,
                "reasoningOutputTokens": 0,
                "totalTokens": 11_839,
            },
            "last": {
                "inputTokens": 120,
                "cachedInputTokens": 0,
                "outputTokens": 6,
                "reasoningOutputTokens": 0,
                "totalTokens": 126,
            },
            "modelContextWindow": 258_400,
        }))
        .expect("normalized usage");
        assert_eq!(
            camel,
            json!({
                "usedTokens": 126,
                "cumulativeUsage": {
                    "inputTokens": 11_833,
                    "outputTokens": 6,
                    "cachedInputTokens": 3456,
                    "cacheCreationInputTokens": 500,
                },
                "totalProcessedTokens": 11_839,
                "maxTokens": 258_400,
                "inputTokens": 120,
                "cachedInputTokens": 0,
                "outputTokens": 6,
                "reasoningOutputTokens": 0,
                "lastUsedTokens": 126,
                "lastInputTokens": 120,
                "lastCachedInputTokens": 0,
                "lastOutputTokens": 6,
                "lastReasoningOutputTokens": 0,
                "compactsAutomatically": true,
            })
        );

        let snake = super::normalize_codex_token_usage(&json!({
            "total_token_usage": {
                "input_tokens": 11_833,
                "cached_input_tokens": 3456,
                "cache_write_input_tokens": 500,
                "output_tokens": 6,
                "reasoning_output_tokens": 0,
                "total_tokens": 11_839,
            },
            "last_token_usage": {
                "input_tokens": 120,
                "cached_input_tokens": 0,
                "output_tokens": 6,
                "reasoning_output_tokens": 0,
                "total_tokens": 126,
            },
            "model_context_window": 258_400,
        }))
        .expect("normalized numeric usage");
        assert_eq!(snake, camel);

        // A zero/absent latest total is not a context-window snapshot.
        assert!(super::normalize_codex_token_usage(&json!({
            "last": {"totalTokens": 0}
        }))
        .is_none());
        assert!(super::normalize_codex_token_usage(&json!({})).is_none());
    }

    #[test]
    fn codex_live_token_usage_projects_deduped_context_window_activity() {
        let conn = assistant_delivery_test_conn();
        let params = json!({
            "threadId": "provider-thread-1",
            "turnId": "provider-turn-1",
            "tokenUsage": {
                "total": {"inputTokens": 11_833, "outputTokens": 6, "totalTokens": 11_839},
                "last": {"inputTokens": 120, "outputTokens": 6, "totalTokens": 126},
                "modelContextWindow": 258_400,
            },
        });
        assert!(super::apply_codex_live_token_usage(
            &conn,
            "thread",
            "turn",
            "provider-thread-1",
            &params,
        )
        .unwrap());
        let rows = context_window_rows(&conn, "thread");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0.as_deref(), Some("turn"));
        assert_eq!(rows[0].1["usedTokens"], json!(126));
        assert_eq!(rows[0].1["maxTokens"], json!(258_400));
        assert_eq!(rows[0].1["provider"], json!("codex"));
        assert_eq!(rows[0].1["usageSessionId"], json!("provider-thread-1"));
        assert_eq!(activity_event_count(&conn), 1);
        assert_eq!(event_count(&conn, "thread.token-usage.updated"), 1);

        // Repeating the same snapshot keeps the projected activity deduped
        // while still journaling the runtime usage event upstream.
        assert!(super::apply_codex_live_token_usage(
            &conn,
            "thread",
            "turn",
            "provider-thread-1",
            &params,
        )
        .unwrap());
        assert_eq!(context_window_rows(&conn, "thread").len(), 1);
        assert_eq!(activity_event_count(&conn), 1);
        assert_eq!(event_count(&conn, "thread.token-usage.updated"), 2);

        let mut changed = params.clone();
        changed["tokenUsage"]["last"]["totalTokens"] = json!(200);
        assert!(super::apply_codex_live_token_usage(
            &conn,
            "thread",
            "turn",
            "provider-thread-1",
            &changed,
        )
        .unwrap());
        let rows = context_window_rows(&conn, "thread");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].1["usedTokens"], json!(200));
        assert_eq!(activity_event_count(&conn), 2);
        assert_eq!(event_count(&conn, "thread.token-usage.updated"), 3);
    }

    #[test]
    fn codex_late_token_usage_appends_deduped_activity_without_reopening_message() {
        let conn = assistant_delivery_test_conn();
        conn.execute(
            "INSERT INTO projection_thread_messages \
             (message_id, thread_id, turn_id, role, text, is_streaming, created_at, updated_at, \
              attachments_json, source, starts_new_turn) \
             VALUES ('late-codex-msg', 'thread', 'turn', 'assistant', 'Settled.', 0, \
                     'now', 'now', '[]', 'native', 0)",
            [],
        )
        .unwrap();
        let key = "thread";
        let tracker = std::sync::Arc::new(crate::acp_runner::AssistantTextTracker::new(
            false,
            "thread",
            "late-codex-msg",
            "turn",
        ));
        super::register_late_codex_assistant(
            key,
            "provider-turn-1",
            "provider-thread-1",
            tracker,
            None,
            std::sync::Arc::new(super::CodexReasoningTracker::new("thread", "turn")),
            "completed",
        );
        let params = json!({
            "turnId": "provider-turn-1",
            "threadId": "provider-thread-1",
            "tokenUsage": {
                "total": {"inputTokens": 11_833, "outputTokens": 6, "totalTokens": 11_839},
                "last": {"inputTokens": 120, "outputTokens": 6, "totalTokens": 126},
                "modelContextWindow": 258_400,
            },
        });
        assert!(super::try_apply_codex_late_runtime_event(
            &conn,
            key,
            "thread/tokenUsage/updated",
            &params,
            901,
        )
        .unwrap());
        let rows = context_window_rows(&conn, "thread");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0.as_deref(), Some("turn"));
        assert_eq!(rows[0].1["usedTokens"], json!(126));
        assert_eq!(rows[0].1["provider"], json!("codex"));
        assert_eq!(rows[0].1["usageSessionId"], json!("provider-thread-1"));
        assert_eq!(activity_event_count(&conn), 1);
        assert_eq!(event_count(&conn, "thread.token-usage.updated"), 1);
        assert!(assistant_delivery_test_payloads(&conn).is_empty());
        assert_eq!(
            assistant_delivery_test_row(&conn, "late-codex-msg").unwrap(),
            ("Settled.".to_string(), 0)
        );

        // A foreign provider turn is ignored.
        let mut foreign = params.clone();
        foreign["turnId"] = json!("provider-turn-other");
        assert!(!super::try_apply_codex_late_runtime_event(
            &conn,
            key,
            "thread/tokenUsage/updated",
            &foreign,
            902,
        )
        .unwrap());
        assert_eq!(context_window_rows(&conn, "thread").len(), 1);
        assert_eq!(activity_event_count(&conn), 1);
        assert_eq!(event_count(&conn, "thread.token-usage.updated"), 1);

        // Repeating the snapshot leaves the settled message and activity intact,
        // while the runtime usage event is still journaled upstream.
        assert!(super::try_apply_codex_late_runtime_event(
            &conn,
            key,
            "thread/tokenUsage/updated",
            &params,
            903,
        )
        .unwrap());
        assert_eq!(context_window_rows(&conn, "thread").len(), 1);
        assert_eq!(activity_event_count(&conn), 1);
        assert_eq!(event_count(&conn, "thread.token-usage.updated"), 2);
        assert_eq!(
            assistant_delivery_test_row(&conn, "late-codex-msg").unwrap(),
            ("Settled.".to_string(), 0)
        );

        let mut changed = params.clone();
        changed["tokenUsage"]["last"]["totalTokens"] = json!(260);
        assert!(super::try_apply_codex_late_runtime_event(
            &conn,
            key,
            "thread/tokenUsage/updated",
            &changed,
            904,
        )
        .unwrap());
        let rows = context_window_rows(&conn, "thread");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].1["usedTokens"], json!(260));
        assert_eq!(activity_event_count(&conn), 2);
        assert_eq!(event_count(&conn, "thread.token-usage.updated"), 3);
        assert_eq!(
            assistant_delivery_test_row(&conn, "late-codex-msg").unwrap(),
            ("Settled.".to_string(), 0)
        );
        assert!(assistant_delivery_test_payloads(&conn).is_empty());
        super::clear_late_codex_assistants_for_thread(key);
    }

    #[test]
    fn turn_diff_runtime_event_matches_upstream_provenance_shape() {
        let patch = "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-π\n+π2\n";
        let event = super::codex_turn_diff_runtime_event(
            "evt-diff-1",
            "thread-1",
            "turn-canonical-1",
            "codex-thread-1",
            "provider-turn-1",
            "2026-01-01T00:00:00.000Z",
            patch,
        );
        assert_eq!(event["eventId"], "evt-diff-1");
        assert_eq!(event["provider"], "codex");
        assert_eq!(event["threadId"], "thread-1");
        assert_eq!(event["turnId"], "turn-canonical-1");
        assert_eq!(event["type"], "turn.diff.updated");
        assert_eq!(event["payload"]["unifiedDiff"], patch);
        assert_eq!(event["raw"]["source"], "codex.app-server.notification");
        assert_eq!(event["raw"]["method"], "turn/diff/updated");
        assert_eq!(event["raw"]["payload"]["unifiedDiffBytes"], patch.len());
        assert!(event["raw"]["payload"].get("synaraTruncated").is_none());
        assert_eq!(event["providerRefs"]["providerThreadId"], "codex-thread-1");
        assert_eq!(event["providerRefs"]["providerTurnId"], "provider-turn-1");
        assert!(!event["raw"].to_string().contains("diff --git"));
    }

    #[test]
    fn extracts_turn_diff_payload_fields_like_codex_adapter() {
        assert_eq!(
            super::codex_turn_diff_text(&json!({"unifiedDiff": "a", "diff": "b", "patch": "c"})),
            "a"
        );
        assert_eq!(super::codex_turn_diff_text(&json!({"diff": "b"})), "b");
        assert_eq!(super::codex_turn_diff_text(&json!({"patch": "c"})), "c");
        assert_eq!(super::codex_turn_diff_text(&json!({})), "");
    }

    fn turn_diff_ingestion_conn() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_turns (
                thread_id TEXT NOT NULL,
                turn_id TEXT,
                state TEXT NOT NULL,
                requested_at TEXT NOT NULL,
                checkpoint_turn_count INTEGER,
                checkpoint_ref TEXT,
                checkpoint_status TEXT,
                checkpoint_files_json TEXT NOT NULL DEFAULT '[]'
            );
            CREATE TABLE provider_runtime_events (
                sequence INTEGER PRIMARY KEY AUTOINCREMENT,
                event_id TEXT NOT NULL UNIQUE,
                thread_id TEXT NOT NULL,
                turn_id TEXT,
                event_type TEXT NOT NULL,
                event_json TEXT NOT NULL CHECK (length(CAST(event_json AS BLOB)) <= 2097152),
                persisted_at TEXT NOT NULL
            );",
        )
        .unwrap();
        conn
    }

    #[test]
    fn turn_diff_notification_persists_runtime_row_and_updates_placeholder() {
        let conn = turn_diff_ingestion_conn();
        conn.execute(
            "INSERT INTO projection_turns \
             (thread_id, turn_id, state, requested_at, checkpoint_files_json) \
             VALUES ('thread-1', 'turn-canonical-1', 'running', '2026-01-01T00:00:00.000Z', '[]')",
            [],
        )
        .unwrap();
        let first_patch = concat!(
            "diff --git a/a.txt b/a.txt\n",
            "--- a/a.txt\n",
            "+++ b/a.txt\n",
            "@@ -1 +1 @@\n",
            "-old\n",
            "+new\n",
        );
        super::ingest_codex_turn_diff_notification(
            &conn,
            "thread-1",
            "turn-canonical-1",
            "codex-thread-1",
            "provider-turn-1",
            &json!({"diff": first_patch}),
            None,
        )
        .unwrap();
        let (checkpoint_ref, status, files): (String, String, String) = conn
            .query_row(
                "SELECT checkpoint_ref, checkpoint_status, checkpoint_files_json \
                 FROM projection_turns WHERE thread_id = 'thread-1' \
                   AND turn_id = 'turn-canonical-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        let first_event_id = checkpoint_ref
            .strip_prefix("provider-diff:")
            .expect("provider diff placeholder")
            .to_string();
        assert_eq!(status, "missing");
        assert_eq!(
            serde_json::from_str::<Value>(&files).unwrap(),
            json!([{"path": "a.txt", "kind": "modified", "additions": 1, "deletions": 1}])
        );
        let (event_type, turn_id, event_json): (String, String, String) = conn
            .query_row(
                "SELECT event_type, turn_id, event_json FROM provider_runtime_events \
                 WHERE event_id = ?1",
                params![first_event_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(event_type, "turn.diff.updated");
        assert_eq!(turn_id, "turn-canonical-1");
        let event: Value = serde_json::from_str(&event_json).unwrap();
        assert_eq!(event["eventId"], first_event_id);
        assert_eq!(event["payload"]["unifiedDiff"], first_patch);
        assert_eq!(event["raw"]["payload"]["unifiedDiffBytes"], first_patch.len());

        let second_patch = concat!(
            "diff --git a/a.txt b/a.txt\n",
            "--- a/a.txt\n",
            "+++ b/a.txt\n",
            "@@ -1 +1,2 @@\n",
            "-old\n",
            "+new\n",
            "+again\n",
        );
        super::ingest_codex_turn_diff_notification(
            &conn,
            "thread-1",
            "turn-canonical-1",
            "codex-thread-1",
            "provider-turn-1",
            &json!({"unifiedDiff": second_patch}),
            None,
        )
        .unwrap();
        let (count, second_ref): (i64, String) = conn
            .query_row(
                "SELECT checkpoint_turn_count, checkpoint_ref FROM projection_turns \
                 WHERE thread_id = 'thread-1' AND turn_id = 'turn-canonical-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(count, 1);
        assert!(second_ref.starts_with("provider-diff:"));
        assert_ne!(second_ref, checkpoint_ref);
        let rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM provider_runtime_events WHERE thread_id = 'thread-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 2);

        let large_patch = format!(
            "diff --git a/huge.txt b/huge.txt\n--- a/huge.txt\n+++ b/huge.txt\n@@ -1 +1 @@\n-{}\n+{}\n",
            "x".repeat(2 * 1024 * 1024),
            "y".repeat(2 * 1024 * 1024),
        );
        super::ingest_codex_turn_diff_notification(
            &conn,
            "thread-1",
            "turn-canonical-1",
            "codex-thread-1",
            "provider-turn-1",
            &json!({"diff": large_patch}),
            None,
        )
        .unwrap();
        let (large_event_json,): (String,) = conn
            .query_row(
                "SELECT event_json FROM provider_runtime_events \
                 WHERE thread_id = 'thread-1' ORDER BY sequence DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?,)),
            )
            .unwrap();
        assert!(large_event_json.len() <= 2 * 1024 * 1024);
        let large_event: Value = serde_json::from_str(&large_event_json).unwrap();
        assert_eq!(
            large_event["raw"]["payload"]["synaraTruncated"],
            json!(true)
        );
        assert_eq!(
            large_event["raw"]["payload"]["reason"],
            json!("provider runtime event exceeded the durable journal size limit")
        );
        assert!(
            large_event["payload"]["unifiedDiff"]
                .as_str()
                .unwrap()
                .len()
                <= 64 * 1024
        );
    }

    fn journal_rows(conn: &rusqlite::Connection, thread_id: &str) -> Vec<(i64, String, String)> {
        let mut stmt = conn
            .prepare(
                "SELECT sequence, event_id, event_type FROM provider_runtime_events \
                 WHERE thread_id = ?1 ORDER BY sequence ASC",
            )
            .unwrap();
        let rows = stmt
            .query_map(params![thread_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        rows
    }

    fn journal_event(conn: &rusqlite::Connection, event_id: &str) -> Value {
        let raw: String = conn
            .query_row(
                "SELECT event_json FROM provider_runtime_events WHERE event_id = ?1",
                params![event_id],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    fn journal_count(conn: &rusqlite::Connection, thread_id: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM provider_runtime_events WHERE thread_id = ?1",
            params![thread_id],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn codex_runtime_journal_keeps_cross_type_arrival_order_and_stable_ids() {
        let conn = turn_diff_ingestion_conn();
        let thread = "thread-order";
        let turn = "turn-order";
        conn.execute(
            "INSERT INTO projection_turns \
             (thread_id, turn_id, state, requested_at, checkpoint_files_json) \
             VALUES (?1, ?2, 'running', '2026-01-01T00:00:00.000Z', '[]')",
            params![thread, turn],
        )
        .unwrap();

        let first_id = super::persist_codex_runtime_event(
            &conn,
            thread,
            turn,
            "pthread-order",
            "pturn-order",
            "item/started",
            &json!({"item": {"id": "item-1", "type": "commandExecution"}}),
        )
        .unwrap();
        super::ingest_codex_turn_diff_notification(
            &conn,
            thread,
            turn,
            "pthread-order",
            "pturn-order",
            &json!({"unifiedDiff": "diff --git a/a.txt b/a.txt\n"}),
            None,
        )
        .unwrap();
        let last_id = super::persist_codex_runtime_event(
            &conn,
            thread,
            turn,
            "pthread-order",
            "pturn-order",
            "item/completed",
            &json!({"item": {"id": "item-1"}}),
        )
        .unwrap();

        // Ordinals are assigned strictly in arrival order across event types,
        // including the synchronously persisted turn diff.
        let scope = super::codex_runtime_event_scope(thread, "pturn-order", turn);
        assert_eq!(first_id, format!("codex-rt:{scope}:0"));
        assert_eq!(last_id, format!("codex-rt:{scope}:2"));

        let rows = journal_rows(&conn, thread);
        let types: Vec<&str> = rows.iter().map(|(_, _, t)| t.as_str()).collect();
        assert_eq!(
            types,
            vec!["item/started", "turn.diff.updated", "item/completed"]
        );
        let sequences: Vec<i64> = rows.iter().map(|(s, _, _)| *s).collect();
        assert!(sequences.windows(2).all(|pair| pair[0] < pair[1]), "{sequences:?}");

        let first = journal_event(&conn, &first_id);
        assert_eq!(first["eventId"], first_id);
        assert_eq!(first["provider"], "codex");
        assert_eq!(first["threadId"], thread);
        assert_eq!(first["turnId"], turn);
        assert_eq!(first["type"], "item/started");
        assert_eq!(first["itemId"], "item-1");
        assert_eq!(
            first["payload"]["item"]["type"],
            json!("commandExecution")
        );
        assert_eq!(first["raw"]["source"], "codex.app-server.notification");
        assert_eq!(first["raw"]["method"], "item/started");
        assert_eq!(first["providerRefs"]["providerThreadId"], "pthread-order");
        assert_eq!(first["providerRefs"]["providerTurnId"], "pturn-order");
    }

    #[test]
    fn codex_runtime_journal_deduplicates_stable_ids_and_rejects_conflicts() {
        let conn = turn_diff_ingestion_conn();
        let thread = "thread-idem";
        let event_id = "codex-rt:thread-idem:pturn-idem:0";
        let params = json!({"delta": "hello"});
        let created_at = "2026-01-01T00:00:00.000Z";

        let first = super::persist_codex_runtime_event_with_identity(
            &conn,
            event_id,
            thread,
            "turn-idem",
            "pthread-idem",
            "pturn-idem",
            "item/agentMessage/delta",
            &params,
            created_at,
        )
        .unwrap();
        // A retried notification with the same id and content is a no-op that
        // returns the original sequence.
        let again = super::persist_codex_runtime_event_with_identity(
            &conn,
            event_id,
            thread,
            "turn-idem",
            "pthread-idem",
            "pturn-idem",
            "item/agentMessage/delta",
            &params,
            created_at,
        )
        .unwrap();
        assert_eq!(first, again);
        assert_eq!(journal_count(&conn, thread), 1);

        let conflict = super::persist_codex_runtime_event_with_identity(
            &conn,
            event_id,
            thread,
            "turn-idem",
            "pthread-idem",
            "pturn-idem",
            "item/agentMessage/delta",
            &json!({"delta": "different"}),
            created_at,
        )
        .unwrap_err();
        assert!(
            conflict.0.contains("reused with different content"),
            "{conflict:?}"
        );
        assert_eq!(journal_count(&conn, thread), 1);
        assert_eq!(journal_event(&conn, event_id)["payload"]["delta"], "hello");
    }

    #[test]
    fn codex_runtime_journal_compacts_oversized_events() {
        let conn = turn_diff_ingestion_conn();
        let thread = "thread-oversize";
        let huge = "x".repeat(3 * 1024 * 1024);
        let event_id = super::persist_codex_runtime_event(
            &conn,
            thread,
            "turn-oversize",
            "pthread-oversize",
            "pturn-oversize",
            "item/completed",
            &json!({"item": {"id": "item-huge"}, "output": huge}),
        )
        .unwrap();

        let raw: String = conn
            .query_row(
                "SELECT event_json FROM provider_runtime_events WHERE event_id = ?1",
                params![event_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(raw.len() <= 2 * 1024 * 1024, "{}", raw.len());
        let event = journal_event(&conn, &event_id);
        assert!(
            event["payload"]["output"].as_str().unwrap().len() <= 64 * 1024,
            "payload string leaf must be shrunk"
        );
        assert_eq!(event["raw"]["payload"]["synaraTruncated"], json!(true));
        assert_eq!(
            event["raw"]["payload"]["reason"],
            json!("provider runtime event exceeded the durable journal size limit")
        );
        // Structural fields survive compaction.
        assert_eq!(event["payload"]["item"]["id"], "item-huge");
        assert_eq!(event["eventId"], event_id);
    }

    #[test]
    fn codex_runtime_journal_preserves_active_then_late_order() {
        let conn = turn_diff_ingestion_conn();
        let thread = "thread-late";
        let turn = "turn-late";
        let provider_turn = "pturn-late";

        let active: Vec<String> = ["item/started", "item/updated"]
            .iter()
            .map(|method| {
                super::persist_codex_runtime_event(
                    &conn,
                    thread,
                    turn,
                    "pthread-late",
                    provider_turn,
                    method,
                    &json!({"method": method}),
                )
                .unwrap()
            })
            .collect();
        // Notifications drained after the terminal event continue the same
        // per-turn ordinals, so their ids never collide with active events.
        let late: Vec<String> = ["item/completed", "turn/completed"]
            .iter()
            .map(|method| {
                super::persist_codex_runtime_event(
                    &conn,
                    thread,
                    turn,
                    "pthread-late",
                    provider_turn,
                    method,
                    &json!({"method": method}),
                )
                .unwrap()
            })
            .collect();

        let scope = super::codex_runtime_event_scope(thread, provider_turn, turn);
        assert_eq!(active[0], format!("codex-rt:{scope}:0"));
        assert_eq!(active[1], format!("codex-rt:{scope}:1"));
        assert_eq!(late[0], format!("codex-rt:{scope}:2"));
        assert_eq!(late[1], format!("codex-rt:{scope}:3"));

        let rows = journal_rows(&conn, thread);
        let ordered_ids: Vec<&str> = rows.iter().map(|(_, id, _)| id.as_str()).collect();
        assert_eq!(
            ordered_ids,
            active
                .iter()
                .chain(late.iter())
                .map(String::as_str)
                .collect::<Vec<_>>()
        );
        let sequences: Vec<i64> = rows.iter().map(|(s, _, _)| *s).collect();
        assert!(sequences.windows(2).all(|pair| pair[0] < pair[1]), "{sequences:?}");

        // A different turn interleaved between active and late must not move
        // either turn's rows or reuse its ids.
        let other = super::persist_codex_runtime_event(
            &conn,
            "thread-late-other",
            "turn-other",
            "pthread-other",
            "pturn-other",
            "item/started",
            &json!({}),
        )
        .unwrap();
        assert!(other.starts_with("codex-rt:thread-late-other:"));
        let late_after_interleave = super::persist_codex_runtime_event(
            &conn,
            thread,
            turn,
            "pthread-late",
            provider_turn,
            "turn/diff/updated-adjacent",
            &json!({}),
        )
        .unwrap();
        assert_eq!(
            late_after_interleave,
            format!("codex-rt:{scope}:4")
        );
        let rows_after = journal_rows(&conn, thread);
        assert_eq!(rows_after.len(), 5);
        assert_eq!(rows_after[4].1, late_after_interleave);
    }

    #[test]
    fn codex_runtime_journal_retention_keeps_checkpoint_placeholder_resolvable() {
        let conn = turn_diff_ingestion_conn();
        let thread = "thread-retain";
        let turn = "turn-retain";
        let provider_turn = "pturn-retain";
        conn.execute(
            "INSERT INTO projection_turns \
             (thread_id, turn_id, state, requested_at, checkpoint_files_json) \
             VALUES (?1, ?2, 'running', '2026-01-01T00:00:00.000Z', '[]')",
            params![thread, turn],
        )
        .unwrap();
        super::ingest_codex_turn_diff_notification(
            &conn,
            thread,
            turn,
            "pthread-retain",
            provider_turn,
            &json!({"unifiedDiff": "diff --git a/a.txt b/a.txt\n"}),
            None,
        )
        .unwrap();
        let placeholder_ref: String = conn
            .query_row(
                "SELECT checkpoint_ref FROM projection_turns WHERE thread_id = ?1 AND turn_id = ?2",
                params![thread, turn],
                |row| row.get(0),
            )
            .unwrap();
        let diff_event_id = placeholder_ref
            .strip_prefix("provider-diff:")
            .expect("provider diff placeholder")
            .to_string();
        let scope = super::codex_runtime_event_scope(thread, provider_turn, turn);
        let early_event_id = format!("codex-rt:{scope}:1");

        // Enough events to cross the per-thread cap several times. Retention
        // runs on the ordered path itself, so no background flush is involved.
        for index in 0..5_184 {
            super::persist_codex_runtime_event(
                &conn,
                thread,
                turn,
                "pthread-retain",
                provider_turn,
                "item/updated",
                &json!({"index": index}),
            )
            .unwrap();
        }

        let retained = journal_count(&conn, thread);
        assert!(
            retained <= 5_000 + 64,
            "retention must bound the thread tail, got {retained}"
        );
        // Old ordinary rows were reclaimed...
        let early_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM provider_runtime_events WHERE event_id = ?1",
                params![early_event_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(early_exists, 0, "unreferenced old event must be pruned");
        // ...but the event a live checkpoint placeholder points at survives,
        // so the placeholder reference stays resolvable.
        let referenced_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM provider_runtime_events WHERE event_id = ?1",
                params![diff_event_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            referenced_exists, 1,
            "checkpoint placeholder event must be retained"
        );
        let resolved: String = conn
            .query_row(
                "SELECT event_json FROM provider_runtime_events WHERE event_id = ?1",
                params![diff_event_id],
                |row| row.get(0),
            )
            .unwrap();
        let resolved: Value = serde_json::from_str(&resolved).unwrap();
        assert_eq!(resolved["type"], "turn.diff.updated");
        assert_eq!(resolved["eventId"], diff_event_id);
    }
}
