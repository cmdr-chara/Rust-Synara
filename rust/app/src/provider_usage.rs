//! Passive provider usage snapshots.
//!
//! Codex goes live through `codex_usage` (user-approved: Codex does not ban
//! OAuth replay, and the rotating-token discipline is ported exactly). Claude
//! and Antigravity tokens remain untouchable — those providers stay passive:
//! the only usage evidence served for them is what the official CLIs emit
//! themselves while running turns (Claude `rate_limit_info`). Runners persist
//! the raw payloads per provider; this module shapes them into the shared
//! `ServerProviderUsageSnapshot` contract.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, LazyLock, Mutex};

use crate::todo::WsErr;

pub fn err_usage(message: &str) -> WsErr {
    WsErr(message.to_string(), None)
}
fn err(message: &str) -> WsErr {
    err_usage(message)
}

pub fn handles(tag: &str) -> bool {
    matches!(
        tag,
        "server.listProviderUsage"
            | "server.getProviderUsageSnapshot"
            | "server.consumeCodexResetCredit"
    )
}

fn usage_dir() -> PathBuf {
    let home = std::env::var("SYNARA_HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from("/tmp"))
                .join(".synara")
        });
    home.join("provider-usage")
}

// Keep legacy filenames for default instances. Instance identifiers can be
// imported, so never interpolate them into a path.
fn record_key(provider: &str, instance: &str) -> String {
    if instance == provider {
        return provider.to_owned();
    }
    let digest = <sha2::Sha256 as sha2::Digest>::digest(instance.as_bytes());
    format!("{provider}-{digest:x}")
}

/// Persist one raw usage payload observed from a provider CLI. Best-effort:
/// usage capture must never break a turn.
pub fn persist(provider: &str, instance_id: Option<&str>, payload: &Value) {
    let instance = instance_id.filter(|id| !id.is_empty()).unwrap_or(provider);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let record = json!({
        "provider": provider,
        "instanceId": instance,
        "capturedAt": crate::todo::iso_from_ms(now_ms),
        "payload": payload,
    });
    let dir = usage_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let key = record_key(provider, instance);
    let path = dir.join(format!("{key}.json"));
    let tmp = dir.join(format!("{key}-{}.tmp", crate::orchestration_engine::uuid_v4()));
    if let Ok(text) = serde_json::to_string(&record) {
        if std::fs::write(&tmp, text).is_ok() {
            if std::fs::rename(&tmp, &path).is_ok() {
                return;
            }
        }
        let _ = std::fs::remove_file(tmp);
    }
}

fn load_record(path: &std::path::Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn epoch_to_iso(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        return Some(s.to_string());
    }
    let secs = v.as_i64()?;
    Some(crate::todo::iso_from_ms(secs * 1000))
}

/// Shape a persisted raw payload into the ServerProviderUsageSnapshot contract:
/// {provider, updatedAt, limits[], usageLines[], source, status?, stale?}.
fn snapshot_from(provider: &str, record: &Value) -> Value {
    let captured = record
        .get("capturedAt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let payload = record.get("payload").cloned().unwrap_or(Value::Null);
    let mut limits: Vec<Value> = Vec::new();
    let mut usage_lines: Vec<Value> = Vec::new();

    if provider == "codex" {
        // app-server notification shape: {rateLimits:{primary,secondary}} or
        // {rateLimitsByLimitId:{codex:{primary,secondary,credits}}}
        let rates = payload
            .pointer("/rateLimitsByLimitId/codex")
            .cloned()
            .or_else(|| payload.get("rateLimits").cloned())
            .unwrap_or(payload.clone());
        for (key, label, fallback_mins) in [
            ("primary", "5h", 300i64),
            ("secondary", "Weekly", 10_080i64),
        ] {
            if let Some(window) = rates.get(key).and_then(Value::as_object) {
                let percent = window.get("usedPercent").and_then(Value::as_f64);
                let resets = window.get("resetsAt").and_then(epoch_to_iso);
                let duration = window
                    .get("windowDurationMins")
                    .and_then(Value::as_i64)
                    .unwrap_or(fallback_mins);
                let mut entry = json!({"window": label, "windowDurationMins": duration});
                if let Some(p) = percent {
                    entry["usedPercent"] = json!(p.clamp(0.0, 100.0));
                }
                if let Some(r) = resets {
                    entry["resetsAt"] = json!(r);
                }
                limits.push(entry);
            }
        }
        if let Some(credits) = rates.get("credits").and_then(Value::as_object) {
            if let Some(balance) = credits
                .get("balance")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    credits
                        .get("balance")
                        .and_then(Value::as_f64)
                        .map(|n| n.to_string())
                })
            {
                usage_lines
                    .push(json!({"label": "Credits", "value": format!("{balance} remaining")}));
            }
        }
    } else {
        // Claude (and any other passive provider): rate_limit_info events only
        // carry rejection/reset signals, so limits stay sparse by design.
        let info = payload
            .get("rate_limit_info")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| payload.as_object().cloned().unwrap_or_default());
        let kind = info
            .get("rateLimitType")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if let Some(resets) = info.get("resetsAt").and_then(epoch_to_iso) {
            limits.push(json!({"window": kind, "usedPercent": 100, "resetsAt": resets}));
        }
    }

    let mut snapshot = json!({
        "provider": provider,
        "instanceId": record["instanceId"].as_str().unwrap_or(provider),
        "updatedAt": captured,
        "limits": limits,
        "usageLines": usage_lines,
        "source": "passive-cli-evidence",
        "stale": true,
    });
    if limits.is_empty() && usage_lines.is_empty() {
        snapshot["detail"] = json!(
            "No live usage evidence yet; passive snapshots update while provider sessions run."
        );
    }
    snapshot
}

/// Merge the live Codex fetch into its snapshot, upstream-style: the live
/// fetcher wins when it answers, passive CLI evidence carries the snapshot
/// when it does not. The fetch itself is TTL-cached inside codex_usage so
/// panel refreshes cannot hammer the endpoint — or burn rotating tokens.
fn with_live_codex(mut snapshot: Value) -> Value {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let id = snapshot["instanceId"].as_str().unwrap_or("codex");
    match crate::codex_usage::fetch_live_codex_usage_cached(id, now_ms) {
        Ok(live) => {
            snapshot["limits"] = live.get("limits").cloned().unwrap_or(json!([]));
            snapshot["usageLines"] = live.get("usageLines").cloned().unwrap_or(json!([]));
            if let Some(plan) = live.get("planName").and_then(|p| p.as_str()) {
                snapshot["planName"] = json!(plan);
            }
            snapshot["source"] = json!("codex-wham-usage");
            snapshot["status"] = json!("ok");
            snapshot["updatedAt"] = json!(crate::todo::iso_from_ms(now_ms));
            snapshot
        }
        Err(e) => {
            if e.0.contains("auth required")
                && snapshot
                    .get("limits")
                    .and_then(Value::as_array)
                    .map(|l| l.is_empty())
                    .unwrap_or(true)
            {
                snapshot["status"] = json!("needs-auth");
                snapshot["detail"] = json!("Sign in with ChatGPT to see Codex usage.");
            } else {
                // Degraded live fetch: passive evidence still serves, marked stale.
                snapshot["stale"] = json!(true);
            }
            snapshot
        }
    }
}

fn all_snapshots() -> Vec<Value> {
    let dir = usage_dir();
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(key) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if let Some(record) = load_record(&path) {
                let provider = record["provider"].as_str().unwrap_or(key);
                let instance = record["instanceId"].as_str().unwrap_or(provider);
                if record_key(provider, instance) != key {
                    continue;
                }
                out.push(snapshot_from(provider, &record));
            }
        }
    }
    for account in crate::provider_instances::derive_instances(&crate::server_settings::current()) {
        if account.driver != "codex" || !account.enabled {
            continue;
        }
        let id = account.instance_id;
        let base = out.iter().position(|v| v["provider"] == "codex" && v["instanceId"] == id)
            .map(|index| out.swap_remove(index))
            .unwrap_or_else(|| json!({"provider":"codex","instanceId":id,"limits":[],"usageLines":[]}));
        out.push(with_live_codex(base));
    }
    out.sort_by(|a, b| {
        a["provider"].as_str().cmp(&b["provider"].as_str())
            .then_with(|| a["instanceId"].as_str().cmp(&b["instanceId"].as_str()))
    });
    out
}

pub fn handle(tag: &str, payload: &Value) -> Result<Value, WsErr> {
    match tag {
        "server.listProviderUsage" => {
            let filter: Vec<String> = payload
                .get("providers")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let mut snapshots = all_snapshots();
            if !filter.is_empty() {
                snapshots.retain(|s| {
                    s.get("provider")
                        .and_then(Value::as_str)
                        .is_some_and(|p| filter.iter().any(|f| f == p))
                });
            }
            Ok(Value::Array(snapshots))
        }
        "server.getProviderUsageSnapshot" => {
            let provider = payload
                .get("provider")
                .and_then(Value::as_str)
                .ok_or_else(|| err("server.getProviderUsageSnapshot requires a provider"))?;
            if provider.is_empty() || !provider.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
                return Err(err("Invalid usage provider"));
            }
            let instance = payload["instanceId"].as_str().unwrap_or(provider);
            let key = record_key(provider, instance);
            let path = usage_dir().join(format!("{key}.json"));
            let base = load_record(&path)
                .filter(|r| r["provider"].as_str().unwrap_or(provider) == provider
                    && r["instanceId"].as_str().unwrap_or(provider) == instance)
                .map(|record| snapshot_from(provider, &record));
            if provider == "codex" {
                // Live-first like upstream: passive evidence is the fallback,
                // not a precondition.
                let base = base.unwrap_or_else(|| {
                    json!({
                        "provider": "codex",
                        "instanceId": instance,
                        "limits": [],
                        "usageLines": [],
                    })
                });
                return Ok(with_live_codex(base));
            }
            let Some(snapshot) = base else {
                return Err(err(&format!(
                    "No passive usage evidence captured for provider '{provider}' yet"
                )));
            };
            Ok(snapshot)
        }
        "server.consumeCodexResetCredit" => {
            consume_codex_reset_credit(payload).map(|outcome| json!({"outcome": outcome}))
        }
        _ => Err(err("unhandled provider usage tag")),
    }
}

// ---- Codex reset-credit consumption ----
//
// Mirrors upstream consumeCodexResetCredit: a short-lived `codex app-server`
// process verifies the account still matches, checks whether any rate-limit
// window is at >=90% used, then consumes the reset credit idempotently. The
// official CLI owns all credential material; Synara never sees a token.

fn can_use_reset_credit(usage: &Value) -> Option<bool> {
    let core = usage
        .pointer("/rateLimitsByLimitId/codex")
        .cloned()
        .or_else(|| usage.get("rateLimits").cloned())?;
    let mut saw_window = false;
    let mut exhausted = false;
    for key in ["primary", "secondary"] {
        if let Some(percent) = core
            .get(key)
            .and_then(|w| w.get("usedPercent"))
            .and_then(Value::as_f64)
        {
            saw_window = true;
            if percent >= 90.0 {
                exhausted = true;
            }
        }
    }
    if saw_window { Some(exhausted) } else { None }
}


const INHERITED_NATIVE_CAPABILITY_KEYS: &[&str] = &[
    "BUN_OPTIONS",
    "ELECTRON_RUN_AS_NODE",
    "NODE_OPTIONS",
    "NODE_PATH",
    "NODE_REPL_SANDBOX_ALLOWED_UNIX_SOCKETS",
];

/// Upstream `buildProviderChildEnvironment({ provider: "codex" })`: Codex is
/// an arbitrary-model profile, so provider credentials pass through, while
/// Synara control-plane state and inherited runtime injection hooks do not.
fn codex_probe_child_environment_from(
    base_environment: Vec<(String, String)>,
) -> Vec<(String, String)> {
    base_environment
        .into_iter()
        .filter(|(key, _)| {
            !key.starts_with("SYNARA_") && !INHERITED_NATIVE_CAPABILITY_KEYS.contains(&key.as_str())
        })
        .collect()
}

fn codex_probe_child_environment() -> Vec<(String, String)> {
    codex_probe_child_environment_from(std::env::vars().collect())
}

fn codex_reset_binary() -> String {
    for key in ["SYNARA_CODEX_CLI", "CODEX_BINARY_PATH"] {
        if let Ok(value) = std::env::var(key) {
            if !value.trim().is_empty() {
                return value;
            }
        }
    }
    crate::server_settings::current()
        .pointer("/providers/codex/binaryPath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("codex")
        .to_string()
}

fn synara_home_from_state_dir(state_dir: &std::path::Path) -> PathBuf {
    if state_dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("userdata"))
    {
        state_dir.parent().unwrap_or(state_dir).to_path_buf()
    } else {
        state_dir.to_path_buf()
    }
}

fn codex_probe_cwd() -> PathBuf {
    synara_home_from_state_dir(std::path::Path::new(&crate::todo::state_dir()))
}

struct ShortLivedRpc {
    stdin: std::process::ChildStdin,
    lines: std::sync::mpsc::Receiver<String>,
    next_id: i64,
}

impl ShortLivedRpc {
    fn spawn() -> Result<(Self, std::process::Child), WsErr> {
        use std::io::BufRead;
        use std::process::Stdio;
        let binary = codex_reset_binary();
        let cwd = codex_probe_cwd();
        let environment = codex_probe_child_environment();
        let mut command = crate::acp_runner::provider_process_command_in_environment(
            &binary,
            &environment,
            Some(cwd.as_path()),
        );
        let mut child = command
            .args(["app-server"])
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| err(&format!("could not launch `codex app-server`: {e}")))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| err("codex app-server stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| err("codex app-server stdout unavailable"))?;
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Ok((
            Self {
                stdin,
                lines: rx,
                next_id: 1,
            },
            child,
        ))
    }

    fn write(&mut self, msg: &Value) -> Result<(), WsErr> {
        use std::io::Write;
        self.stdin
            .write_all(msg.to_string().as_bytes())
            .and_then(|_| self.stdin.write_all(b"\n"))
            .and_then(|_| self.stdin.flush())
            .map_err(|e| err(&format!("codex write: {e}")))
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, WsErr> {
        let id = self.next_id;
        self.next_id += 1;
        self.write(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(err(&format!("codex app-server timed out on {method}")));
            }
            let line = self
                .lines
                .recv_timeout(remaining)
                .map_err(|_| err(&format!("codex app-server timed out on {method}")))?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if v.get("id").and_then(Value::as_i64) != Some(id) {
                continue;
            }
            if let Some(error) = v.get("error") {
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("codex app-server error");
                return Err(err(&format!("{method} failed: {message}")));
            }
            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}

struct ActiveReset {
    idempotency_key: String,
    result: Mutex<Option<Result<&'static str, String>>>,
    finished: Condvar,
}

static ACTIVE_RESETS: LazyLock<Mutex<HashMap<String, Arc<ActiveReset>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn consume_codex_reset_credit_once(
    account_id: &str,
    idempotency_key: &str,
    credit_id: Option<&str>,
) -> Result<&'static str, WsErr> {
    let (mut rpc, mut child) = ShortLivedRpc::spawn()?;
    let result = (|| -> Result<&'static str, WsErr> {
        rpc.call(
            "initialize",
            json!({
                "clientInfo": {"name": "synara_desktop", "title": "Synara Desktop", "version": "0.1.0"},
                "capabilities": {"experimentalApi": true},
            }),
        )?;
        rpc.write(&json!({"jsonrpc":"2.0","method":"initialized"}))?;

        let usage = rpc.call("account/rateLimits/read", json!({}))?;
        let usage_account = usage.get("accountId").and_then(Value::as_str).unwrap_or("");
        if usage_account != account_id {
            return Err(err(
                "The Codex account changed. Refresh usage before using a reset.",
            ));
        }
        let Some(can_use) = can_use_reset_credit(&usage) else {
            return Err(err(
                "Current Codex usage is unavailable. Retry the same attempt when it returns.",
            ));
        };
        if !can_use {
            return Ok("nothingToReset");
        }
        let mut params = json!({"idempotencyKey": idempotency_key});
        if let Some(cid) = credit_id {
            params["creditId"] = json!(cid);
        }
        let result = rpc.call("account/rateLimitResetCredit/consume", params)?;
        match result.get("outcome").and_then(Value::as_str) {
            Some("reset") => Ok("reset"),
            Some("nothingToReset") => Ok("nothingToReset"),
            Some("noCredit") => Ok("noCredit"),
            Some("alreadyRedeemed") => Ok("alreadyRedeemed"),
            _ => Err(err(
                "Codex returned an unknown reset result. Retry the same attempt.",
            )),
        }
    })();
    let _ = child.kill();
    let _ = child.wait();
    result
}

fn consume_codex_reset_credit(payload: &Value) -> Result<&'static str, WsErr> {
    let account_id = payload
        .get("accountId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err("server.consumeCodexResetCredit requires accountId"))?;
    let idempotency_key = payload
        .get("idempotencyKey")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err("server.consumeCodexResetCredit requires idempotencyKey"))?;
    let credit_id = payload.get("creditId").and_then(Value::as_str);

    let (state, owner) = {
        let mut active = ACTIVE_RESETS.lock().unwrap();
        if let Some(existing) = active.get(account_id) {
            if existing.idempotency_key != idempotency_key {
                return Err(err("A reset is already in progress for this Codex account."));
            }
            (Arc::clone(existing), false)
        } else {
            let state = Arc::new(ActiveReset {
                idempotency_key: idempotency_key.to_string(),
                result: Mutex::new(None),
                finished: Condvar::new(),
            });
            active.insert(account_id.to_string(), Arc::clone(&state));
            (state, true)
        }
    };

    if !owner {
        let mut result = state.result.lock().unwrap();
        while result.is_none() {
            result = state.finished.wait(result).unwrap();
        }
        return match result.as_ref().unwrap() {
            Ok(outcome) => Ok(outcome),
            Err(message) => Err(err(message)),
        };
    }

    let outcome = consume_codex_reset_credit_once(account_id, idempotency_key, credit_id);
    let stored = match &outcome {
        Ok(value) => Ok(*value),
        Err(cause) => Err(cause.0.clone()),
    };
    {
        let mut result = state.result.lock().unwrap();
        *result = Some(stored);
        state.finished.notify_all();
    }
    ACTIVE_RESETS.lock().unwrap().remove(account_id);
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_snapshot_keeps_secondary_instances_separate_from_default_and_legacy() {
        let record = json!({
            "instanceId":"codex_work",
            "payload":{"rateLimits":{"primary":{"usedPercent":27}}}
        });
        let snapshot = snapshot_from("codex", &record);
        assert_eq!(snapshot["instanceId"], "codex_work");
        assert_eq!(snapshot["limits"][0]["usedPercent"], 27.0);
        assert_eq!(snapshot_from("codex", &json!({}))["instanceId"], "codex");
        assert_eq!(record_key("codex","codex"), "codex");
        assert_ne!(record_key("codex","codex_work"), record_key("codex","codex_home"));
        assert!(!record_key("codex","../work").contains('/'));
    }

    #[test]
    fn codex_probe_environment_keeps_credentials_and_strips_control_plane() {
        let filtered = codex_probe_child_environment_from(vec![
            ("PATH".to_string(), "bin".to_string()),
            ("OPENAI_API_KEY".to_string(), "provider-key".to_string()),
            ("SYNARA_HOME".to_string(), "control-plane".to_string()),
            ("SYNARA_CODEX_CLI".to_string(), "launcher-only".to_string()),
            ("NODE_OPTIONS".to_string(), "--require injection".to_string()),
        ]);
        assert_eq!(
            filtered,
            vec![
                ("PATH".to_string(), "bin".to_string()),
                ("OPENAI_API_KEY".to_string(), "provider-key".to_string()),
            ]
        );
    }

    #[test]
    fn codex_probe_cwd_is_synara_home_not_userdata() {
        assert_eq!(
            synara_home_from_state_dir(std::path::Path::new("/tmp/synara-home/userdata")),
            PathBuf::from("/tmp/synara-home")
        );
        assert_eq!(
            synara_home_from_state_dir(std::path::Path::new("/tmp/other-state")),
            PathBuf::from("/tmp/other-state")
        );
    }
}
