//! Provider data served from on-disk caches the upstream writes under
//! `userdata/`: `provider-status/*.json` snapshots (already wire-shaped
//! ServerProviderStatus objects) and `provider-models/catalogs.json`
//! (normalized model catalogs). Lets listModels and the statuses stream
//! answer without provider CLIs installed.

use rusqlite::params;
use serde_json::{Value, json};

use crate::orchestration_snapshot::open_state_copy;
use crate::process_command::{CliCommandResult, run_command_with_timeout, terminate_process_id};
use crate::todo::{WsErr, state_dir};

fn err(msg: impl Into<String>) -> WsErr {
    WsErr(msg.into(), Some("PROVIDER"))
}

/// 5-minute in-memory discovery cache, matching upstream
/// OMP_MODEL_DISCOVERY_CACHE_MS. CLI/ACP discovery spawns a provider process;
/// without caching, every composer open pays that cost. Transient failures
/// (results carrying an `error` key) are never cached so a retry can recover.
const DISCOVERY_CACHE_TTL_MS: i64 = 5 * 60_000;

/// Upstream `OMP_MODEL_DISCOVERY_TIMEOUT_MS`: `omp models --json` discovery is
/// bounded so a hung CLI cannot hold the shared OMP discovery lock forever.
const OMP_MODEL_DISCOVERY_TIMEOUT_MS: u64 = 30_000;

/// Upstream `OMP_DISCOVERY_CACHE_MAX_ENTRIES`: OMP keeps at most this many
/// entries per discovery cache (models and commands have separate maps).
const OMP_DISCOVERY_CACHE_MAX_ENTRIES: usize = 16;

fn discovery_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, (i64, Value)>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, (i64, Value)>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// OMP's discovery caches preserve insertion order so a write refreshes an
/// existing key and overflow evicts the oldest entry, matching upstream
/// `setOmpDiscoveryCacheEntry` (delete, set, then trim from the front).
#[derive(Default)]
struct OmpDiscoveryCache {
    entries: Vec<(String, (i64, Value))>,
}

impl OmpDiscoveryCache {
    fn delete(&mut self, key: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|(entry_key, _)| entry_key != key);
        self.entries.len() != before
    }

    fn get(&self, key: &str, force_reload: bool, now_ms: i64) -> Option<Value> {
        if force_reload {
            return None;
        }
        let (expires_at, value) = self
            .entries
            .iter()
            .find(|(entry_key, _)| entry_key == key)
            .map(|(_, entry)| entry)?;
        if *expires_at <= now_ms {
            return None;
        }
        let mut cached = value.clone();
        cached["cached"] = json!(true);
        Some(cached)
    }

    fn set(&mut self, key: &str, value: Value, now_ms: i64, ttl_ms: i64) {
        self.delete(key);
        self.entries.push((key.to_string(), (now_ms + ttl_ms, value)));
        while self.entries.len() > OMP_DISCOVERY_CACHE_MAX_ENTRIES {
            self.entries.remove(0);
        }
    }
}

fn omp_model_discovery_cache() -> &'static std::sync::Mutex<OmpDiscoveryCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<OmpDiscoveryCache>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(OmpDiscoveryCache::default()))
}

fn omp_command_discovery_cache() -> &'static std::sync::Mutex<OmpDiscoveryCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<OmpDiscoveryCache>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(OmpDiscoveryCache::default()))
}

fn lookup_omp_discovery_cache(
    cache: &std::sync::Mutex<OmpDiscoveryCache>,
    key: &str,
    force_reload: bool,
) -> Option<Value> {
    let cache = cache.lock().ok()?;
    cache.get(key, force_reload, now_ms_i64())
}

fn store_omp_discovery_cache_entry(
    cache: &std::sync::Mutex<OmpDiscoveryCache>,
    key: &str,
    value: &Value,
) {
    if value.get("error").is_some() {
        return;
    }
    if let Ok(mut cache) = cache.lock() {
        cache.set(key, value.clone(), now_ms_i64(), DISCOVERY_CACHE_TTL_MS);
    }
}

/// One upstream-style OMP discovery lock shared by the model and command
/// adapters (`Semaphore.make(1)` in OmpAdapter). Only OMP misses take it, and
/// unrelated providers never wait on it. Cache hits bypass the lock entirely;
/// a miss re-checks the cache after acquiring so a concurrent duplicate miss
/// reuses the first result instead of spawning a second discovery process.
fn omp_discovery_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

fn acquire_omp_discovery_lock() -> std::sync::MutexGuard<'static, ()> {
    omp_discovery_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn now_ms_i64() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn cached_discovery(key: &str, force_reload: bool) -> Option<Value> {
    if force_reload {
        return None;
    }
    let cache = discovery_cache().lock().ok()?;
    let (expires_at, value) = cache.get(key)?;
    if *expires_at <= now_ms_i64() {
        return None;
    }
    let mut cached = value.clone();
    cached["cached"] = json!(true);
    Some(cached)
}

fn store_discovery_with_ttl(key: &str, value: &Value, ttl_ms: i64) {
    if value.get("error").is_some() {
        return;
    }
    if let Ok(mut cache) = discovery_cache().lock() {
        cache.insert(key.to_string(), (now_ms_i64() + ttl_ms, value.clone()));
    }
}

fn store_discovery(key: &str, value: &Value) {
    store_discovery_with_ttl(key, value, DISCOVERY_CACHE_TTL_MS);
}

fn store_discovery_permanently(key: &str, value: &Value) {
    if value.get("error").is_some() {
        return;
    }
    if let Ok(mut cache) = discovery_cache().lock() {
        cache.insert(key.to_string(), (i64::MAX, value.clone()));
    }
}

pub fn handles(tag: &str) -> bool {
    matches!(
        tag,
        "provider.listModels"
            | "provider.compactThread"
            | "provider.stopIdleRuntimeSession"
            | "provider.getComposerCapabilities"
            | "provider.listCommands"
            | "provider.listAgents"
            | "provider.prewarmThread"
            | "server.listExternalMcpIntegrations"
            | "server.refreshProviders"
            | "server.updateProvider"
    ) || (true
        && matches!(
            tag,
            "server.createExternalMcpIntegration"
                | "server.revokeExternalMcpIntegration"
                | "server.updateExternalMcpIntegration"
                | "server.refreshExternalMcpPairing"
        ))
}

pub fn handle(tag: &str, payload: &Value) -> Result<Value, WsErr> {
    match tag {
        "provider.listModels" => list_models(payload),
        "provider.compactThread" => compact_thread(payload),
        "provider.stopIdleRuntimeSession" => stop_idle_runtime_session(payload),
        "provider.getComposerCapabilities" => composer_capabilities(payload),
        "provider.listCommands" => list_commands(payload),
        "provider.listAgents" => list_agents(payload),
        "provider.prewarmThread" => prewarm_thread(payload),
        "server.listExternalMcpIntegrations" => list_external_mcp_integrations(),
        "server.createExternalMcpIntegration" => create_external_mcp_integration(payload),
        "server.revokeExternalMcpIntegration" => revoke_external_mcp_integration(payload),
        "server.updateExternalMcpIntegration" => update_external_mcp_integration(payload),
        "server.refreshExternalMcpPairing" => refresh_external_mcp_pairing(payload),
        "server.refreshProviders" => refresh_providers(),
        "server.updateProvider" => update_provider(payload),
        _ => Err(err("unhandled provider tag")),
    }
}

const PROVIDER_STATUS_ORDER: &[&str] = &[
    "codex",
    "claudeAgent",
    "cursor",
    "antigravity",
    "grok",
    "droid",
    "devin",
    "opencode",
    "pi",
    "omp",
];
const DISABLED_PROVIDER_STATUS_MESSAGE: &str = "Provider is disabled in Synara settings.";

fn canonical_provider_status_driver(provider: &str) -> String {
    // Rune's first status snapshots used the CLI name `claude`; upstream's
    // driver kind is `claudeAgent`.
    if provider == "claude" {
        "claudeAgent".to_string()
    } else {
        provider.to_string()
    }
}

fn normalize_provider_status(mut snap: Value) -> Value {
    let provider = snap
        .get("provider")
        .and_then(Value::as_str)
        .map(canonical_provider_status_driver)
        .unwrap_or_default();
    if provider.is_empty() {
        return snap;
    }
    let driver = snap
        .get("driver")
        .and_then(Value::as_str)
        .map(canonical_provider_status_driver)
        .filter(|driver| !driver.is_empty())
        .unwrap_or_else(|| provider.clone());
    let instance_id = snap
        .get("instanceId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|instance_id| !instance_id.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| driver.clone());
    snap["provider"] = json!(provider);
    snap["driver"] = json!(driver);
    snap["instanceId"] = json!(instance_id);
    if snap.get("version").is_none_or(Value::is_null) {
        if let Some(version) = snap
            .get("installedVersion")
            .and_then(Value::as_str)
            .filter(|version| !version.is_empty())
        {
            snap["version"] = json!(version);
        }
    }
    if snap
        .get("status")
        .and_then(Value::as_str)
        .is_none_or(|status| status == "unknown")
    {
        snap["status"] = json!("warning");
    }
    if snap.get("authStatus").and_then(Value::as_str).is_none() {
        snap["authStatus"] = json!("unknown");
    }
    if snap.get("checkedAt").and_then(Value::as_str).is_none() {
        snap["checkedAt"] = json!(iso_now());
    }
    snap
}

fn provider_status_identity(status: &Value) -> (String, String) {
    (
        status
            .get("driver")
            .and_then(Value::as_str)
            .or_else(|| status.get("provider").and_then(Value::as_str))
            .map(canonical_provider_status_driver)
            .unwrap_or_default(),
        status
            .get("instanceId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    )
}

fn read_provider_statuses_from_disk() -> Vec<Value> {
    let dir = std::path::PathBuf::from(state_dir()).join("provider-status");
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return out;
    };
    let mut names: Vec<_> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().map(|x| x == "json").unwrap_or(false))
        .collect();
    names.sort();
    for path in names {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                let normalized = normalize_provider_status(v);
                if !normalized
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .is_empty()
                {
                    out.push(normalized);
                }
            }
        }
    }
    out
}

fn project_status_for_instance(
    status: &Value,
    instance: &crate::provider_instances::ResolvedInstance,
) -> Value {
    let mut projected = status.clone();
    projected["provider"] = json!(instance.driver);
    projected["driver"] = json!(instance.driver);
    projected["instanceId"] = json!(instance.instance_id);
    projected["displayName"] = json!(instance.display_name);
    projected["enabled"] = json!(instance.enabled);
    projected
}

fn make_suppressed_provider_version_advisory(
    status: &Value,
    current_version: Option<Value>,
) -> Value {
    json!({
        "status": "unknown",
        "currentVersion": current_version.unwrap_or_else(|| {
            status.get("version").cloned().unwrap_or(Value::Null)
        }),
        "latestVersion": Value::Null,
        "updateCommand": Value::Null,
        "canUpdate": false,
        "checkedAt": status.get("checkedAt").cloned().unwrap_or(Value::Null),
        "message": Value::Null,
    })
}

fn suppress_provider_version_advisory(status: &Value) -> Value {
    let mut suppressed = status.clone();
    suppressed["versionAdvisory"] = make_suppressed_provider_version_advisory(status, None);
    suppressed
}

fn disabled_provider_instance_status(
    instance: &crate::provider_instances::ResolvedInstance,
    checked_at: &str,
    current_version: Option<Value>,
) -> Value {
    let mut disabled = json!({
        "provider": instance.driver,
        "instanceId": instance.instance_id,
        "driver": instance.driver,
        "displayName": instance.display_name,
        "enabled": false,
        "status": "warning",
        "available": false,
        "authStatus": "unknown",
        "checkedAt": checked_at,
        "message": DISABLED_PROVIDER_STATUS_MESSAGE,
    });
    disabled["versionAdvisory"] =
        make_suppressed_provider_version_advisory(&disabled, current_version);
    disabled
}

fn unchecked_provider_instance_status(
    instance: &crate::provider_instances::ResolvedInstance,
    checked_at: &str,
) -> Value {
    json!({
        "provider": instance.driver,
        "instanceId": instance.instance_id,
        "driver": instance.driver,
        "displayName": instance.display_name,
        "enabled": instance.enabled,
        "status": "warning",
        "available": false,
        "authStatus": "unknown",
        "checkedAt": checked_at,
        "message": "Provider instance has not been checked yet.",
    })
}

/// Project cached readiness through the current provider-instance settings,
/// upstream `projectProviderStatusesForSettings`. Stale cache files for removed
/// instances are not wire-visible, while newly added instances surface as
/// unchecked until their first probe.
fn project_provider_statuses(statuses: Vec<Value>, settings: &Value) -> Vec<Value> {
    let mut status_by_instance = std::collections::HashMap::new();
    for status in statuses {
        status_by_instance.insert(provider_status_identity(&status), status);
    }
    let instances = crate::provider_instances::derive_instances(settings);
    let checked_at = iso_now();
    let mut projected = Vec::new();
    for provider in PROVIDER_STATUS_ORDER {
        let provider_instances: Vec<_> = instances
            .iter()
            .filter(|instance| instance.driver == *provider)
            .collect();
        if provider_instances.is_empty() {
            continue;
        }
        let default_status = status_by_instance.get(&((*provider).to_string(), (*provider).to_string()));
        let default_checked_at = default_status
            .and_then(|status| status.get("checkedAt"))
            .and_then(Value::as_str)
            .unwrap_or(&checked_at);
        if provider_instances.iter().all(|instance| !instance.enabled) {
            let default_version = default_status.and_then(|status| status.get("version").cloned());
            for instance in provider_instances.iter().copied() {
                projected.push(disabled_provider_instance_status(
                    instance,
                    default_checked_at,
                    default_version.clone(),
                ));
            }
            continue;
        }
        for instance in provider_instances.iter().copied() {
            let exact_status = status_by_instance.get(&(instance.driver.clone(), instance.instance_id.clone()));
            let status = exact_status.or(if instance.is_default {
                default_status
            } else {
                None
            });
            if !instance.enabled {
                let checked = status
                    .and_then(|status| status.get("checkedAt"))
                    .and_then(Value::as_str)
                    .unwrap_or(default_checked_at);
                let current_version = status
                    .and_then(|status| status.get("version").cloned())
                    .or_else(|| {
                        default_status.and_then(|status| status.get("version").cloned())
                    });
                projected.push(disabled_provider_instance_status(
                    instance,
                    checked,
                    current_version,
                ));
                continue;
            }
            if let Some(status) = status {
                let visible = if settings
                    .get("enableProviderUpdateChecks")
                    .and_then(Value::as_bool)
                    == Some(false)
                {
                    suppress_provider_version_advisory(status)
                } else {
                    status.clone()
                };
                projected.push(project_status_for_instance(&visible, instance));
                continue;
            }
            if !instance.is_default || provider_instances.len() > 1 {
                projected.push(unchecked_provider_instance_status(instance, default_checked_at));
            }
        }
    }
    projected.sort_by(|left, right| {
        let rank = |row: &Value| {
            PROVIDER_STATUS_ORDER
                .iter()
                .position(|provider| {
                    Some(*provider) == row.get("provider").and_then(Value::as_str)
                })
                .unwrap_or(usize::MAX)
        };
        rank(left).cmp(&rank(right)).then_with(|| {
            left.get("instanceId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .cmp(
                    right
                        .get("instanceId")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                )
        })
    });
    projected
}

fn provider_update_state_key(driver: &str, instance_id: &str) -> String {
    format!("{driver}\0{instance_id}")
}

fn provider_update_states() -> &'static std::sync::Mutex<std::collections::HashMap<String, Value>> {
    static STATES: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, Value>>> =
        std::sync::OnceLock::new();
    STATES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn set_provider_update_state(driver: &str, instance_id: &str, state: Value) {
    if let Ok(mut states) = provider_update_states().lock() {
        if state.get("status").and_then(Value::as_str) == Some("idle") {
            states.remove(&provider_update_state_key(driver, instance_id));
        } else {
            states.insert(provider_update_state_key(driver, instance_id), state);
        }
    }
}

fn provider_account_identities() -> &'static std::sync::Mutex<std::collections::HashMap<String, Value>> {
    static IDENTITIES: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, Value>>,
    > = std::sync::OnceLock::new();
    IDENTITIES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn set_provider_account_identity(
    driver: &str,
    instance_id: &str,
    email: Option<&str>,
    organization: Option<&str>,
) {
    if let Ok(mut identities) = provider_account_identities().lock() {
        let key = provider_update_state_key(driver, instance_id);
        if email.is_none() && organization.is_none() {
            identities.remove(&key);
        } else {
            identities.insert(
                key,
                json!({
                    "accountEmail": email,
                    "accountOrganization": organization,
                }),
            );
        }
    }
}

fn apply_volatile_provider_update_states(mut rows: Vec<Value>) -> Vec<Value> {
    let states = provider_update_states()
        .lock()
        .map(|states| states.clone())
        .unwrap_or_default();
    let identities = provider_account_identities()
        .lock()
        .map(|identities| identities.clone())
        .unwrap_or_default();
    for row in rows.iter_mut() {
        let driver = row
            .get("driver")
            .and_then(Value::as_str)
            .or_else(|| row.get("provider").and_then(Value::as_str))
            .unwrap_or_default()
            .to_string();
        let instance_id = row
            .get("instanceId")
            .and_then(Value::as_str)
            .unwrap_or(&driver)
            .to_string();
        let key = provider_update_state_key(&driver, &instance_id);
        if let Some(state) = states.get(&key) {
            row["updateState"] = state.clone();
        } else if let Some(object) = row.as_object_mut() {
            // Update state is volatile upstream: a value accidentally left in
            // an older cache file must not become durable just because it was
            // read back from disk.
            object.remove("updateState");
        }
        if let Some(identity) = identities.get(&key) {
            if let Some(email) = identity.get("accountEmail").and_then(Value::as_str) {
                row["accountEmail"] = json!(email);
            }
            if let Some(organization) = identity
                .get("accountOrganization")
                .and_then(Value::as_str)
            {
                row["accountOrganization"] = json!(organization);
            }
        } else if let Some(object) = row.as_object_mut() {
            object.remove("accountEmail");
            object.remove("accountOrganization");
        }
    }
    rows
}

/// Provider statuses in upstream wire order, projected through the current
/// provider-instance settings rather than exposing raw cache files directly.
pub(crate) fn provider_statuses() -> Vec<Value> {
    apply_volatile_provider_update_states(project_provider_statuses(
        read_provider_statuses_from_disk(),
        &crate::server_settings::current(),
    ))
}

fn fallback_model_name(slug: &str) -> String {
    slug.rsplit('/').next().unwrap_or(slug).to_string()
}

fn parse_opencode_models_output(output: &str) -> Vec<Value> {
    let lines: Vec<&str> = output.lines().collect();
    let mut models = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let candidate = lines[index].trim();
        index += 1;
        let Some((provider_id, model_id)) = candidate.split_once('/') else {
            continue;
        };
        if provider_id.is_empty() || model_id.is_empty() || candidate.contains(char::is_whitespace)
        {
            continue;
        }
        let mut object = Value::Null;
        if index < lines.len() && lines[index].trim_start().starts_with('{') {
            let mut json_text = String::new();
            let mut depth = 0i32;
            let mut started = false;
            while index < lines.len() {
                let line = lines[index];
                index += 1;
                json_text.push_str(line);
                json_text.push('\n');
                for ch in line.chars() {
                    match ch {
                        '{' => {
                            depth += 1;
                            started = true;
                        }
                        '}' => depth -= 1,
                        _ => {}
                    }
                }
                if started && depth <= 0 {
                    break;
                }
            }
            object = serde_json::from_str(&json_text).unwrap_or(Value::Null);
        }
        let variants = object
            .get("variants")
            .and_then(Value::as_object)
            .map(|variants| variants.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        let efforts = object
            .get("reasoning_options")
            .or_else(|| object.get("reasoningOptions"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut model = json!({
            "slug": candidate,
            "providerID": object.get("providerID").and_then(Value::as_str).unwrap_or(provider_id),
            "modelID": object.get("id").and_then(Value::as_str).unwrap_or(model_id),
            "name": object.get("name").and_then(Value::as_str).unwrap_or_else(|| fallback_model_name(candidate).leak()),
            "variants": variants,
            "supportedReasoningEfforts": efforts,
        });
        if let Some(default_effort) = object
            .get("defaultReasoningEffort")
            .or_else(|| object.get("default_reasoning_effort"))
            .cloned()
        {
            model["defaultReasoningEffort"] = default_effort;
        }
        models.push(model);
    }
    models.sort_by(|a, b| {
        a.get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(b.get("name").and_then(Value::as_str).unwrap_or(""))
            .then(
                a.get("slug")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(b.get("slug").and_then(Value::as_str).unwrap_or("")),
            )
    });
    models.dedup_by(|a, b| a.get("slug") == b.get("slug"));
    models
}

fn opencode_cli_process_command(
    binary: &str,
    instance_id: Option<&str>,
) -> Result<std::process::Command, WsErr> {
    let environment =
        crate::opencode_runner::opencode_process_environment_for_instance(instance_id)?;
    Ok(crate::acp_runner::provider_process_command_in_environment(
        binary,
        &environment,
        None,
    ))
}

fn discover_opencode_models(instance_id: Option<&str>) -> Result<Vec<Value>, WsErr> {
    let binary = crate::opencode_runner::opencode_binary_for_instance(instance_id);
    let mut command = opencode_cli_process_command(&binary, instance_id)?;
    let mut output = command
        .args(["models", "--verbose"])
        .output()
        .map_err(|e| err(format!("failed to execute opencode models: {e}")))?;
    if !output.status.success() {
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .to_lowercase();
        if combined.contains("unknown") && combined.contains("verbose") {
            let mut fallback_command = opencode_cli_process_command(&binary, instance_id)?;
            output = fallback_command
                .args(["models"])
                .output()
                .map_err(|e| err(format!("failed to execute opencode models: {e}")))?;
        }
    }
    if !output.status.success() {
        return Err(err(format!(
            "opencode models exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let models = parse_opencode_models_output(&stdout);
    if models.is_empty() {
        Err(err("opencode models returned no models"))
    } else {
        Ok(models)
    }
}

fn omp_thinking_label(value: &str) -> String {
    match value {
        "off" => "Off".to_string(),
        "auto" => "Auto".to_string(),
        "minimal" => "Minimal".to_string(),
        "low" => "Low".to_string(),
        "medium" => "Medium".to_string(),
        "high" => "High".to_string(),
        "max" => "Max".to_string(),
        "xhigh" => "XHigh".to_string(),
        other => {
            let mut chars = other.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                .unwrap_or_default()
        }
    }
}

fn parse_omp_models_output(output: &str) -> Vec<Value> {
    let parsed: Value = serde_json::from_str(output).unwrap_or(Value::Null);
    let raw_models = if parsed.is_array() {
        parsed.as_array().cloned().unwrap_or_default()
    } else {
        parsed
            .get("models")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let valid_efforts = [
        "off", "auto", "minimal", "low", "medium", "high", "max", "xhigh",
    ];
    let mut seen = std::collections::HashSet::new();
    let mut models = Vec::new();
    for entry in raw_models {
        let slug = entry
            .get("selector")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if slug.is_empty() || name.is_empty() || !seen.insert(slug.to_string()) {
            continue;
        }
        let mut seen_efforts = std::collections::HashSet::new();
        let efforts = entry
            .get("thinking")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(Value::as_str)
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| {
                valid_efforts.contains(&value.as_str()) && seen_efforts.insert(value.clone())
            })
            .map(|value| json!({"value": value, "label": omp_thinking_label(&value)}))
            .collect::<Vec<_>>();
        let mut model = json!({"slug": slug, "name": name});
        let provider_id = entry
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !provider_id.is_empty() {
            model["upstreamProviderId"] = json!(provider_id);
        }
        if !efforts.is_empty() {
            model["supportedReasoningEfforts"] = json!(efforts);
        }
        models.push(model);
    }
    models
}

fn devin_string_field<'a>(object: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        object
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    })
}

fn devin_words(text: &str) -> Vec<String> {
    text.to_ascii_lowercase()
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

fn infer_devin_effort(model: &str, label: Option<&str>) -> Option<&'static str> {
    let words = devin_words(&format!("{} {}", model, label.unwrap_or("")));
    let has = |needles: &[&str]| words.iter().any(|word| needles.contains(&word.as_str()));
    if has(&["no", "none", "off"]) && (has(&["thinking"]) || has(&["none", "off"])) {
        return Some("none");
    }
    if has(&["minimal"]) {
        return Some("minimal");
    }
    if has(&["low"]) {
        return Some("low");
    }
    if has(&["medium"]) {
        return Some("medium");
    }
    if has(&["xhigh"]) || (has(&["extra"]) && has(&["high"])) {
        return Some("xhigh");
    }
    if has(&["high"]) {
        return Some("high");
    }
    if has(&["max"]) {
        return Some("max");
    }
    None
}

fn is_devin_fast_variant(model: &str, label: Option<&str>) -> bool {
    let words = devin_words(&format!("{} {}", model, label.unwrap_or("")));
    words
        .iter()
        .any(|word| matches!(word.as_str(), "fast" | "lightning" | "priority"))
}

fn is_devin_thinking_variant(model: &str, label: Option<&str>) -> bool {
    let words = devin_words(&format!("{} {}", model, label.unwrap_or("")));
    words.iter().any(|word| word == "thinking")
        && !(words.iter().any(|word| word == "no") && words.iter().any(|word| word == "thinking"))
        && infer_devin_effort(model, label).is_none()
}

fn devin_context_window(tokens: Option<i64>, model: &str) -> Option<String> {
    if let Some(tokens) = tokens {
        if tokens >= 1_000_000 && tokens % 1_000_000 == 0 {
            return Some(format!("{}m", tokens / 1_000_000));
        }
        if tokens >= 1_000 && tokens % 1_000 == 0 {
            return Some(format!("{}k", tokens / 1_000));
        }
        if tokens > 0 {
            return Some(tokens.to_string());
        }
    }
    let lower = model.to_ascii_lowercase();
    for part in lower.split(|ch: char| ch == '-' || ch == '_') {
        if part.ends_with('m')
            && part[..part.len() - 1]
                .chars()
                .all(|ch| ch.is_ascii_digit() || ch == '.')
        {
            return Some(part.to_string());
        }
    }
    None
}

fn parse_devin_variant(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let model = devin_string_field(value, &["model_uid", "modelUid", "uid", "model"])?;
    let label =
        devin_string_field(value, &["label", "name", "displayName", "title"]).map(str::to_string);
    let tokens = object
        .get("maxContextTokens")
        .or_else(|| object.get("max_context_tokens"))
        .or_else(|| object.get("contextWindowTokens"))
        .or_else(|| object.get("context_tokens"))
        .and_then(Value::as_i64);
    Some(json!({"model": model, "label": label, "maxContextTokens": tokens}))
}

fn collect_devin_families(value: &Value, models: &mut Vec<Value>, depth: usize) {
    if depth > 12 {
        return;
    }
    if let Some(entries) = value.as_array() {
        for entry in entries {
            collect_devin_families(entry, models, depth + 1);
        }
        return;
    }
    let Some(object) = value.as_object() else {
        return;
    };
    let has_variant_identity =
        devin_string_field(value, &["model_uid", "modelUid", "uid"]).is_some();
    let slug = if has_variant_identity {
        devin_string_field(value, &["family_uid", "familyUid", "slug"])
    } else {
        devin_string_field(value, &["slug", "family_uid", "familyUid", "id", "model"])
    };
    if let Some(slug) = slug {
        let variants = value
            .get("variants")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(parse_devin_variant)
            .collect::<Vec<_>>();
        let mut model = json!({"slug": slug, "variants": variants});
        if let Some(name) =
            devin_string_field(value, &["family_label", "name", "label", "displayName"])
        {
            model["name"] = json!(name);
        }
        if let Some(description) = devin_string_field(value, &["description", "details"]) {
            model["description"] = json!(description);
        }
        models.push(model);
    } else if let Some(model_uid) = devin_string_field(value, &["model_uid", "modelUid", "uid"]) {
        let mut model = json!({"slug": model_uid, "variants": []});
        if let Some(name) = devin_string_field(value, &["label", "name", "displayName", "title"]) {
            model["name"] = json!(name);
        }
        models.push(model);
    }
    for (key, nested) in object {
        if key != "variants" && (nested.is_object() || nested.is_array()) {
            collect_devin_families(nested, models, depth + 1);
        }
    }
}

fn parse_devin_models_output(output: &str) -> Vec<Value> {
    let trimmed = output.trim().trim_start_matches('\u{feff}');
    let mut candidates = vec![trimmed.to_string()];
    if let Some(first) = trimmed.find(|ch| ch == '[' || ch == '{') {
        let last = trimmed
            .rfind('}')
            .into_iter()
            .chain(trimmed.rfind(']'))
            .max();
        if let Some(last) = last {
            if last > first {
                candidates.push(trimmed[first..=last].to_string());
            }
        }
    }
    for candidate in candidates {
        let Ok(parsed) = serde_json::from_str::<Value>(&candidate) else {
            continue;
        };
        let mut families = Vec::new();
        collect_devin_families(&parsed, &mut families, 0);
        if !families.is_empty() {
            return families;
        }
    }
    Vec::new()
}

#[derive(Clone, Debug)]
struct DevinPairingVariant {
    uid: String,
    lead: String,
    effort: String,
    sidekick: String,
    speed: &'static str,
    canonical: bool,
    label: Option<String>,
}

fn humanize_devin_token(value: &str) -> String {
    value
        .split(|ch| ch == '-' || ch == '_' || ch == '/' || ch == '.')
        .filter(|part| !part.is_empty())
        .map(|part| match part.to_ascii_lowercase().as_str() {
            "gpt" => "GPT".to_string(),
            "swe" => "SWE".to_string(),
            "ai" => "AI".to_string(),
            "xhigh" => "Extra High".to_string(),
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

fn devin_pairing_speed(core: &str) -> (&str, &'static str) {
    for (suffix, speed) in [
        ("-ultrafast", "ultrafast"),
        ("-lightning", "ultrafast"),
        ("-priority", "fast"),
        ("-fast", "fast"),
    ] {
        if let Some(stripped) = core.strip_suffix(suffix) {
            if !stripped.is_empty() {
                return (stripped, speed);
            }
        }
    }
    (core, "standard")
}

fn devin_pairing_effort(lead_core: &str) -> Option<(String, String)> {
    const KNOWN: &[&str] = &[
        "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra", "adaptive", "thinking",
    ];
    let (lead, effort) = lead_core.rsplit_once('-')?;
    KNOWN
        .contains(&effort)
        .then(|| (lead.to_string(), effort.to_string()))
}

fn parse_devin_pairing_variants(slug: &str, variants: &[Value]) -> Vec<DevinPairingVariant> {
    struct RawEntry {
        uid: String,
        label: Option<String>,
        lead_core: String,
        sidekick: String,
        speed: &'static str,
    }
    let direct = format!("{slug}-");
    let dotted = format!("{}-", slug.replace('.', "-"));
    let raw_entries = variants
        .iter()
        .filter_map(|variant| {
            let uid = variant.get("model").and_then(Value::as_str)?.trim();
            if uid.is_empty() {
                return None;
            }
            let rest = if let Some(rest) = uid.strip_prefix(&direct) {
                rest
            } else if dotted != direct {
                uid.strip_prefix(&dotted)?
            } else {
                return None;
            };
            let (lead_part, sidekick) = rest.split_once("-sidekick-")?;
            if lead_part.trim().is_empty() || sidekick.trim().is_empty() {
                return None;
            }
            let (core, speed) = devin_pairing_speed(lead_part.trim());
            if core.is_empty() {
                return None;
            }
            Some(RawEntry {
                uid: uid.to_string(),
                label: variant
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                lead_core: core.to_string(),
                sidekick: sidekick.trim().to_string(),
                speed,
            })
        })
        .collect::<Vec<_>>();
    if raw_entries.is_empty() {
        return Vec::new();
    }
    let mut known_leads = raw_entries
        .iter()
        .filter_map(|entry| devin_pairing_effort(&entry.lead_core).map(|(lead, _)| lead))
        .collect::<Vec<_>>();
    known_leads.sort_by_key(|lead| std::cmp::Reverse(lead.len()));
    known_leads.dedup();
    let mut parsed = raw_entries
        .into_iter()
        .map(|entry| {
            let (lead, effort) =
                if let Some((lead, effort)) = devin_pairing_effort(&entry.lead_core) {
                    (lead, effort)
                } else if let Some(lead) = known_leads
                    .iter()
                    .find(|lead| entry.lead_core.starts_with(&format!("{lead}-")))
                {
                    (lead.clone(), entry.lead_core[lead.len() + 1..].to_string())
                } else {
                    (entry.lead_core.clone(), String::new())
                };
            DevinPairingVariant {
                uid: entry.uid,
                lead,
                effort,
                sidekick: entry.sidekick,
                speed: entry.speed,
                canonical: false,
                label: entry.label,
            }
        })
        .collect::<Vec<_>>();
    let mut canonical_keys = std::collections::HashSet::new();
    for index in 0..parsed.len() {
        if parsed[index].speed != "standard" {
            continue;
        }
        let key = format!("{}\0{}", parsed[index].lead, parsed[index].sidekick);
        if canonical_keys.insert(key) {
            parsed[index].canonical = true;
        }
    }
    parsed
}

fn canonical_pairing_for_parts(
    variants: &[DevinPairingVariant],
    raw: &DevinPairingVariant,
) -> Option<String> {
    if raw.canonical {
        return Some(raw.uid.clone());
    }
    variants
        .iter()
        .find(|candidate| {
            candidate.canonical && candidate.lead == raw.lead && candidate.sidekick == raw.sidekick
        })
        .map(|candidate| candidate.uid.clone())
}


fn strip_label_suffix_case_insensitive<'a>(mut text: &'a str, suffix: &str) -> &'a str {
    if text.len() > suffix.len() && text.to_ascii_lowercase().ends_with(&suffix.to_ascii_lowercase()) {
        text = text[..text.len() - suffix.len()].trim_end();
    }
    text
}

fn devin_pairing_compact_label(variant: &DevinPairingVariant) -> String {
    if let Some(label) = variant.label.as_deref() {
        if let Some((lead_label, sidekick_label)) = label.split_once(" + ") {
            let mut lead = lead_label.trim();
            if variant.speed == "ultrafast" {
                lead = strip_label_suffix_case_insensitive(lead, " Ultrafast");
                lead = strip_label_suffix_case_insensitive(lead, " Lightning");
            } else if variant.speed == "fast" {
                lead = strip_label_suffix_case_insensitive(lead, " Fast");
                lead = strip_label_suffix_case_insensitive(lead, " Priority");
            }
            if !variant.effort.is_empty() {
                let effort_label = match variant.effort.as_str() {
                    "none" => " None",
                    "minimal" => " Minimal",
                    "low" => " Low",
                    "medium" => " Medium",
                    "high" => " High",
                    "xhigh" => " Extra High",
                    "max" => " Max",
                    "ultra" => " Ultra",
                    "adaptive" => " Adaptive",
                    "thinking" => " Thinking",
                    _ => "",
                };
                if !effort_label.is_empty() {
                    lead = strip_label_suffix_case_insensitive(lead, effort_label);
                }
            }
            if !lead.is_empty() && !sidekick_label.trim().is_empty() {
                return format!("{} + {}", lead, sidekick_label.trim());
            }
        }
    }
    format!(
        "{} + {}",
        humanize_devin_token(&variant.lead),
        humanize_devin_token(&variant.sidekick)
    )
}

fn devin_pairing_variants(slug: &str, variants: &[Value]) -> Vec<Value> {
    parse_devin_pairing_variants(slug, variants)
        .into_iter()
        .filter(|variant| variant.canonical)
        .map(|variant| {
            let compact = devin_pairing_compact_label(&variant);
            json!({
                "model": variant.uid,
                "label": variant.label.unwrap_or(compact.clone()),
                "compactLabel": compact,
                "lead": variant.lead,
                "sidekick": variant.sidekick,
            })
        })
        .collect()
}

pub(crate) fn canonical_devin_pairing_model(model: &str, selection: &Value) -> Option<String> {
    let explicit = selection
        .pointer("/options/modelVariant")
        .and_then(Value::as_str)
        .unwrap_or(model);
    if !model.contains("-sidekick-") && !explicit.contains("-sidekick-") {
        return None;
    }
    let models = devin_discovery_result_for_instance(
        selection.get("instanceId").and_then(Value::as_str),
    );
    let families = models.get("models").and_then(Value::as_array)?;
    for family in families {
        let variants = family.get("modelVariants").and_then(Value::as_array)?;
        let slug = family.get("slug").and_then(Value::as_str).unwrap_or("");
        let parsed = parse_devin_pairing_variants(slug, variants);
        let Some(raw) = parsed
            .iter()
            .find(|variant| variant.uid == explicit || variant.uid == model)
        else {
            continue;
        };
        return canonical_pairing_for_parts(&parsed, raw);
    }
    None
}

fn devin_effort_label(value: &str) -> &'static str {
    match value {
        "none" => "None",
        "minimal" => "Minimal",
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" => "Extra High",
        "max" => "Max",
        _ => "Low",
    }
}

fn merge_devin_models(families: Vec<Value>) -> Vec<Value> {
    let effort_order = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];
    let mut seen = std::collections::HashSet::new();
    let mut models = Vec::new();
    for family in families {
        let slug = family
            .get("slug")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if slug.is_empty() || !seen.insert(slug.to_ascii_lowercase()) {
            continue;
        }
        let variants = family
            .get("variants")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let pairing_variants = devin_pairing_variants(slug, &variants);
        let has_pairing = !pairing_variants.is_empty();
        let mut efforts = if has_pairing {
            vec!["low", "medium", "high", "xhigh", "max"]
        } else {
            variants
                .iter()
                .filter_map(|variant| {
                    infer_devin_effort(
                        variant.get("model").and_then(Value::as_str).unwrap_or(""),
                        variant.get("label").and_then(Value::as_str),
                    )
                })
                .collect::<Vec<_>>()
        };
        efforts.sort_by_key(|effort| {
            effort_order
                .iter()
                .position(|candidate| candidate == effort)
                .unwrap_or(effort_order.len())
        });
        efforts.dedup();
        let mut contexts = variants
            .iter()
            .filter_map(|variant| {
                devin_context_window(
                    variant.get("maxContextTokens").and_then(Value::as_i64),
                    variant.get("model").and_then(Value::as_str).unwrap_or(""),
                )
            })
            .collect::<Vec<_>>();
        contexts.sort();
        contexts.dedup();
        let context_values = if contexts.len() > 1 {
            contexts.clone()
        } else {
            Vec::new()
        };
        let has_fast = !has_pairing && variants.iter().any(|variant| {
            is_devin_fast_variant(
                variant.get("model").and_then(Value::as_str).unwrap_or(""),
                variant.get("label").and_then(Value::as_str),
            )
        });
        let has_thinking = variants.iter().any(|variant| {
            is_devin_thinking_variant(
                variant.get("model").and_then(Value::as_str).unwrap_or(""),
                variant.get("label").and_then(Value::as_str),
            )
        });
        let has_plain = variants.iter().any(|variant| {
            let model = variant.get("model").and_then(Value::as_str).unwrap_or("");
            let label = variant.get("label").and_then(Value::as_str);
            !is_devin_thinking_variant(model, label) && infer_devin_effort(model, label).is_none()
        });
        let has_thinking_toggle = has_thinking && has_plain;
        let mut model = json!({
            "slug": slug,
            "name": family.get("name").and_then(Value::as_str).unwrap_or(slug),
        });
        if let Some(description) = family.get("description").cloned() {
            model["description"] = description;
        }
        if !efforts.is_empty() {
            model["supportedReasoningEfforts"] = json!(
                efforts
                    .iter()
                    .map(|effort| json!({"value": effort, "label": devin_effort_label(effort)}))
                    .collect::<Vec<_>>()
            );
            model["defaultReasoningEffort"] = json!(if has_pairing { "max" } else { efforts[0] });
        }
        if has_pairing {
            model["pairingVariants"] = json!(pairing_variants);
            model["optionDescriptors"] = json!([
                {"id":"thought_level","label":"Thinking","type":"select","currentValue":"max","options":[
                    {"id":"low","label":"Low"},
                    {"id":"medium","label":"Medium"},
                    {"id":"high","label":"High"},
                    {"id":"xhigh","label":"Extra High"},
                    {"id":"max","label":"Max","isDefault":true},
                ]},
                {"id":"speed","label":"Speed","type":"select","currentValue":"standard","options":[
                    {"id":"standard","label":"Standard","isDefault":true},
                    {"id":"ultrafast","label":"Ultrafast"},
                ]},
            ]);
        }
        if has_fast {
            model["supportsFastMode"] = json!(true);
        }
        if has_thinking_toggle {
            model["supportsThinkingToggle"] = json!(true);
        }
        if context_values.len() > 1 {
            model["contextWindowOptions"] = json!(context_values.iter().enumerate().map(|(index, value)| json!({"value": value, "label": value.to_ascii_uppercase(), "isDefault": index == 0})).collect::<Vec<_>>());
            model["defaultContextWindow"] = json!(context_values[0]);
        }
        let variant_descriptors = variants
            .iter()
            .filter_map(|variant| {
                let variant_model = variant.get("model").and_then(Value::as_str)?;
                let label = variant.get("label").and_then(Value::as_str);
                let mut object = json!({"model": variant_model});
                if let Some(label) = label {
                    object["label"] = json!(label);
                }
                if let Some(effort) = infer_devin_effort(variant_model, label) {
                    object["reasoningEffort"] = json!(effort);
                }
                if !context_values.is_empty() {
                    if let Some(context) = devin_context_window(
                        variant.get("maxContextTokens").and_then(Value::as_i64),
                        variant_model,
                    ) {
                        object["contextWindow"] = json!(context);
                    }
                }
                if has_fast {
                    object["fastMode"] = json!(is_devin_fast_variant(variant_model, label));
                }
                if has_thinking_toggle {
                    object["thinking"] = json!(is_devin_thinking_variant(variant_model, label));
                }
                Some(object)
            })
            .collect::<Vec<_>>();
        if !variant_descriptors.is_empty() {
            model["modelVariants"] = json!(variant_descriptors);
        }
        models.push(model);
    }
    models
}

fn devin_static_models() -> Vec<Value> {
    vec![
        json!({
            "slug":"swe-2-1","name":"SWE 2.1","defaultReasoningEffort":"max",
            "supportedReasoningEfforts":[
                {"value":"low","label":"Low"},
                {"value":"medium","label":"Medium"},
                {"value":"high","label":"High"},
                {"value":"xhigh","label":"Extra High"},
                {"value":"max","label":"Max"},
            ],
            "modelVariants":[
                {"model":"swe-2-1-low","reasoningEffort":"low"},
                {"model":"swe-2-1-medium","reasoningEffort":"medium"},
                {"model":"swe-2-1-high","reasoningEffort":"high"},
                {"model":"swe-2-1-xhigh","reasoningEffort":"xhigh"},
                {"model":"swe-2-1-max","reasoningEffort":"max"},
            ],
        }),
        json!({"slug":"adaptive","name":"Adaptive"}),
        json!({
            "slug":"swe-2","name":"SWE 2","defaultReasoningEffort":"high",
            "supportedReasoningEfforts":[
                {"value":"medium","label":"Medium"},
                {"value":"high","label":"High"},
                {"value":"max","label":"Max"},
            ],
            "modelVariants":[
                {"model":"swe-2-medium","reasoningEffort":"medium"},
                {"model":"swe-2-high","reasoningEffort":"high"},
                {"model":"swe-2-max","reasoningEffort":"max"},
            ],
        }),
        json!({
            "slug":"swe-2-flash","name":"SWE 2 Flash","defaultReasoningEffort":"medium",
            "supportedReasoningEfforts":[
                {"value":"medium","label":"Medium"},
                {"value":"high","label":"High"},
                {"value":"max","label":"Max"},
            ],
            "modelVariants":[
                {"model":"swe-2-flash-medium","reasoningEffort":"medium"},
                {"model":"swe-2-flash-high","reasoningEffort":"high"},
                {"model":"swe-2-flash-max","reasoningEffort":"max"},
            ],
        }),
    ]
}

pub(crate) fn devin_discovery_result_for_instance(instance_id: Option<&str>) -> Value {
    let fallback =
        json!({"models": devin_static_models(), "source": "devin.static", "cached": false});
    let Some(binary) = crate::acp_runner::resolve_provider_cli_for_instance("devin", instance_id)
    else {
        return fallback;
    };
    let mut command = match crate::acp_runner::provider_process_command_for_provider_instance(
        "devin",
        &binary,
        instance_id,
        None,
    ) {
        Ok(command) => command,
        Err(error) => {
            let mut result = fallback;
            result["error"] = json!(error.0);
            return result;
        }
    };
    let output = match command
        .args(["models", "list", "--format", "json"])
        .output()
    {
        Ok(output) => output,
        Err(error) => {
            let mut result = fallback;
            result["error"] = json!(format!("failed to execute devin models list: {error}"));
            return result;
        }
    };
    if !output.status.success() {
        let mut result = fallback;
        result["error"] = json!(format!(
            "devin models list exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
        return result;
    }
    let models = merge_devin_models(parse_devin_models_output(&String::from_utf8_lossy(
        &output.stdout,
    )));
    if models.is_empty() {
        let mut result = fallback;
        result["error"] = json!("devin models list returned no models");
        result
    } else {
        json!({"models": models, "source": "devin-cli", "cached": false})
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

fn parse_cursor_reasoning_effort(model: &str) -> Option<String> {
    let lower_model = model.trim().to_ascii_lowercase();
    let tokens = lower_model.split('-').collect::<Vec<_>>();
    for index in (0..tokens.len()).rev() {
        let token = tokens[index];
        if token.is_empty() {
            continue;
        }
        if token == "xhigh" || (token == "high" && index > 0 && tokens[index - 1] == "extra") {
            return Some("xhigh".to_string());
        }
        if matches!(token, "max" | "none" | "low" | "medium" | "high") {
            return Some(token.to_string());
        }
    }
    None
}

fn cursor_cli_one_million_context(model: &str) -> bool {
    let normalized = model.trim().to_ascii_lowercase();
    if normalized.starts_with("gpt-5.5-")
        || normalized.starts_with("claude-4.6-opus")
        || normalized.starts_with("claude-4.6-sonnet")
    {
        return true;
    }
    if normalized.starts_with("claude-fable-5-")
        || normalized.starts_with("claude-opus-4-7-")
        || normalized.starts_with("claude-opus-4-8-")
    {
        return true;
    }
    normalized.starts_with("gpt-5.4-low")
        || normalized.starts_with("gpt-5.4-medium")
        || normalized.starts_with("gpt-5.4-high")
        || normalized.starts_with("gpt-5.4-xhigh")
        || normalized.starts_with("gpt-5.4-extra-high")
}

fn infer_cursor_upstream(slug: &str, name: &str) -> (&'static str, &'static str) {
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

fn parse_cursor_models_output(output: &str) -> Vec<Value> {
    let mut seen = std::collections::HashSet::new();
    let mut models = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed == "Available models" || trimmed.starts_with("Tip:") {
            continue;
        }
        let Some((slug, raw_name)) = trimmed.split_once(" - ") else {
            continue;
        };
        let slug = slug.trim();
        let raw_name = raw_name.trim();
        if slug.is_empty() || raw_name.is_empty() || !seen.insert(slug.to_string()) {
            continue;
        }
        let lower_name = raw_name.to_ascii_lowercase();
        let name = if lower_name.ends_with(" (default)") || lower_name.ends_with(" (current)") {
            raw_name[..raw_name.len() - 10].trim().to_string()
        } else {
            raw_name.to_string()
        };
        let (provider_id, provider_name) = infer_cursor_upstream(slug, &name);
        let lower = slug.to_ascii_lowercase();
        let effort = parse_cursor_reasoning_effort(&lower);
        let mut model = json!({
            "slug": slug,
            "name": if name.is_empty() { raw_name.to_string() } else { name },
            "upstreamProviderId": provider_id,
            "upstreamProviderName": provider_name,
        });
        if lower.ends_with("-fast") {
            model["supportsFastMode"] = json!(true);
        }
        if lower.contains("-thinking") {
            model["supportsThinkingToggle"] = json!(true);
        }
        if let Some(effort) = effort {
            model["supportedReasoningEfforts"] =
                json!([{"value": effort, "label": cursor_reasoning_label(&effort)}]);
            model["defaultReasoningEffort"] = json!(effort);
        }
        if cursor_cli_one_million_context(&lower) {
            model["contextWindowOptions"] = json!([{"value":"1m","label":"1M","isDefault":true}]);
            model["defaultContextWindow"] = json!("1m");
        }
        models.push(model);
    }
    models
}

fn cursor_discovery_result(instance_id: Option<&str>) -> Result<Value, WsErr> {
    let binary = crate::acp_runner::resolve_provider_cli_for_instance("cursor", instance_id)
        .ok_or_else(|| err("Cursor does not support CLI discovery"))?;
    let mut command = crate::acp_runner::provider_process_command_for_provider_instance(
        "cursor",
        &binary,
        instance_id,
        None,
    )?;
    command.env("NO_BROWSER", "true");
    command.env("BROWSER", "www-browser");
    let output = command
        .arg("models")
        .output()
        .map_err(|e| err(format!("failed to execute cursor-agent models: {e}")))?;
    if !output.status.success() {
        return Err(err(format!(
            "cursor-agent models exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let models = parse_cursor_models_output(&stdout);
    if models.is_empty() {
        return Err(err("Cursor model discovery returned no models"));
    }
    Ok(json!({"models": models, "source": "cursor-cli", "cached": false, "degraded": true}))
}

fn antigravity_effort_label(value: &str) -> String {
    value
        .split(|ch| ch == '-' || ch == '_' || ch == ' ')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .map(|first| {
                    first.to_uppercase().collect::<String>()
                        + chars.as_str().to_ascii_lowercase().as_str()
                })
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_antigravity_model_label(line: &str) -> Option<(String, Option<String>)> {
    let mut stripped = String::new();
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for inner in chars.by_ref() {
                if inner.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            stripped.push(ch);
        }
    }
    let stripped = stripped.trim();
    if stripped.is_empty() {
        return None;
    }
    let label_column = stripped
        .split_once('\t')
        .map(|(_, label)| label.trim())
        .unwrap_or(stripped)
        .trim_start_matches(['*', '•', '-', ' '])
        .trim();
    if label_column.is_empty() {
        return None;
    }
    if label_column.ends_with(')') {
        if let Some(open) = label_column.rfind('(') {
            let model = label_column[..open].trim();
            let effort = label_column[open + 1..label_column.len() - 1].trim();
            if !model.is_empty() && !effort.is_empty() {
                return Some((model.to_string(), Some(effort.to_ascii_lowercase())));
            }
        }
    }
    Some((label_column.to_string(), None))
}

fn parse_antigravity_models_output(output: &str) -> Vec<Value> {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for line in output.lines() {
        let Some((model, effort)) = parse_antigravity_model_label(line) else {
            continue;
        };
        if let Some((_, efforts)) = groups.iter_mut().find(|(name, _)| *name == model) {
            if let Some(effort) = effort {
                if !efforts.contains(&effort) {
                    efforts.push(effort);
                }
            }
        } else {
            groups.push((model, effort.into_iter().collect()));
        }
    }
    let order = ["low", "medium", "high", "thinking"];
    let defaults = [
        ("Gemini 3.7 Flash", "high"),
        ("Gemini 3.6 Flash", "medium"),
        ("Gemini 3.5 Flash", "medium"),
        ("Gemini 3.1 Pro", "low"),
        ("Claude Sonnet 4.6", "thinking"),
        ("Claude Opus 4.6", "thinking"),
        ("Claude 3.7 Sonnet", "thinking"),
        ("DeepSeek V4 Flash Max", "high"),
        ("GPT-OSS 120B", "medium"),
    ];
    let mut models = Vec::new();
    for (model, mut efforts) in groups {
        efforts.sort_by_key(|effort| {
            order
                .iter()
                .position(|candidate| candidate == effort)
                .unwrap_or(order.len())
        });
        let preferred = defaults
            .iter()
            .find(|(name, _)| *name == model)
            .map(|(_, effort)| *effort);
        let default = preferred
            .filter(|preferred| efforts.iter().any(|effort| effort == preferred))
            .or_else(|| efforts.first().map(String::as_str));
        let mut object = json!({"slug": model, "name": model});
        if !efforts.is_empty() {
            object["supportedReasoningEfforts"] =
                json!(efforts
                .iter()
                .map(|effort| json!({"value": effort, "label": antigravity_effort_label(effort)}))
                .collect::<Vec<_>>());
            if let Some(default) = default {
                object["defaultReasoningEffort"] = json!(default);
            }
        }
        models.push(object);
    }
    models
}

fn antigravity_discovery_result(instance_id: Option<&str>) -> Result<Value, WsErr> {
    let binary = crate::acp_runner::resolve_provider_cli_for_instance("antigravity", instance_id)
        .ok_or_else(|| err("Antigravity does not support CLI discovery"))?;
    let mut command = crate::acp_runner::provider_process_command_for_provider_instance(
        "antigravity",
        &binary,
        instance_id,
        None,
    )?;
    command.env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    command.env("NO_BROWSER", "true");
    let output = command
        .arg("models")
        .output()
        .map_err(|e| err(format!("failed to execute agy models: {e}")))?;
    if !output.status.success() {
        return Err(err(format!(
            "agy models exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let models = parse_antigravity_models_output(&stdout);
    if models.is_empty() {
        return Err(err("Antigravity model discovery returned no models"));
    }
    Ok(json!({"models": models, "source": "antigravity-cli", "cached": false}))
}

fn grok_family(slug: &str) -> &'static str {
    let lower = slug.trim().to_ascii_lowercase();
    let mut major_minor = None;
    if let Some(rest) = lower.strip_prefix("grok-") {
        let mut parts = rest.split('.');
        if let (Some(major), Some(minor)) = (parts.next(), parts.next()) {
            let minor_digits: String = minor.chars().take_while(|ch| ch.is_ascii_digit()).collect();
            if let (Ok(major), Ok(minor)) = (major.parse::<u32>(), minor_digits.parse::<u32>()) {
                major_minor = Some((major, minor));
            }
        }
    }
    let versioned_new =
        major_minor.is_some_and(|(major, minor)| major > 4 || (major == 4 && minor >= 5));
    if !versioned_new
        && (lower.contains("build")
            || lower.contains("code-fast")
            || lower == "grok-4"
            || lower == "grok-4.3"
            || lower.starts_with("grok-4.3-"))
    {
        return "build";
    }
    match major_minor {
        Some((major, minor)) if major == 4 && minor == 5 => "4.5",
        Some((major, minor)) if major > 4 || (major == 4 && minor >= 6) => "4.6",
        _ => "build",
    }
}

fn grok_effort(value: &str, label: &str, description: Option<&str>, default: bool) -> Value {
    let mut effort = json!({"value": value, "label": label});
    if let Some(description) = description {
        effort["description"] = json!(description);
    }
    if default {
        effort["isDefault"] = json!(true);
    }
    effort
}

fn grok_reasoning_efforts(slug: &str) -> (Vec<Value>, Option<&'static str>) {
    let cli = |value: &'static str, label: &'static str, default: bool| {
        let description = match value {
            "low" => Some("Quick, fast implementations"),
            "medium" => Some("Balanced effort with standard implementation and testing"),
            "high" => Some("Higher implementation quality with extensive reasoning"),
            "xhigh" => Some("Highest effort and reasoning level"),
            _ => None,
        };
        grok_effort(value, label, description, default)
    };
    match grok_family(slug) {
        "build" => (
            vec![
                grok_effort("none", "None", None, false),
                grok_effort("low", "Low", None, true),
                grok_effort("medium", "Medium", None, false),
                grok_effort("high", "High", None, false),
            ],
            Some("low"),
        ),
        "4.5" => (
            vec![
                cli("low", "Low", false),
                cli("medium", "Medium", false),
                cli("high", "High", true),
            ],
            Some("high"),
        ),
        _ => (
            vec![
                cli("low", "Low", false),
                cli("medium", "Medium", false),
                cli("high", "High", true),
                cli("xhigh", "Extra High", false),
            ],
            Some("high"),
        ),
    }
}

fn humanize_grok_slug(slug: &str) -> String {
    if slug == "grok-build-0.1" {
        return "Grok Build 0.1".to_string();
    }
    if slug == "grok-build" {
        return "Grok 4.3".to_string();
    }
    slug.split('-')
        .map(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_grok_models_output(output: &str) -> Vec<(String, bool)> {
    let mut models = Vec::new();
    let mut in_available = false;
    let mut fallback_default = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if in_available && !models.is_empty() {
                break;
            }
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("default model:") {
            fallback_default = trimmed[trimmed.len() - rest.len()..]
                .split_whitespace()
                .next()
                .map(str::to_string);
            continue;
        }
        if lower.starts_with("available models:") {
            in_available = true;
            continue;
        }
        if !in_available {
            continue;
        }
        let entry = trimmed
            .strip_prefix("* ")
            .or_else(|| trimmed.strip_prefix("- "))
            .unwrap_or(trimmed);
        let end = entry
            .find(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '/' | '-')))
            .unwrap_or(entry.len());
        let slug = entry[..end].trim();
        if slug.is_empty() {
            continue;
        }
        let is_default = entry[end..].to_ascii_lowercase().contains("default");
        models.push((slug.to_string(), is_default));
    }
    if models.is_empty() {
        if let Some(default) = fallback_default {
            models.push((default, true));
        }
    }
    models.sort_by_key(|(_, is_default)| !*is_default);
    models
}

fn grok_discovery_result(instance_id: Option<&str>) -> Result<Value, WsErr> {
    let binary = crate::acp_runner::resolve_provider_cli_for_instance("grok", instance_id)
        .ok_or_else(|| err("Grok does not support CLI discovery"))?;
    let mut command = crate::acp_runner::provider_process_command_for_provider_instance(
        "grok",
        &binary,
        instance_id,
        None,
    )?;
    let output = command
        .arg("models")
        .output()
        .map_err(|e| err(format!("failed to execute grok models: {e}")))?;
    if !output.status.success() {
        return Err(err(format!(
            "grok models exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut seen = std::collections::HashSet::new();
    let mut models = Vec::new();
    for (slug, _) in parse_grok_models_output(&stdout) {
        if !seen.insert(slug.to_ascii_lowercase()) {
            continue;
        }
        let (efforts, default_effort) = grok_reasoning_efforts(&slug);
        let mut model = json!({
            "slug": slug,
            "name": humanize_grok_slug(&slug),
            "supportedReasoningEfforts": efforts,
        });
        if let Some(default_effort) = default_effort {
            model["defaultReasoningEffort"] = json!(default_effort);
        }
        models.push(model);
    }
    if models.is_empty() {
        return Err(err("Grok model discovery returned no models"));
    }
    Ok(json!({"models": models, "source": "grok-cli", "cached": false, "degraded": false}))
}

/// Upstream `buildOmpProcessEnv`: the account boundary environment plus the
/// effective agent dir as `PI_CODING_AGENT_DIR`, so `omp models --json` reads
/// the same profile directory as a session would.
fn omp_discovery_execution_environment(
    instance: &crate::provider_instances::ResolvedInstance,
    agent_dir: Option<&str>,
) -> Result<Vec<(String, String)>, WsErr> {
    let mut environment = provider_process_environment(instance).map_err(err)?;
    if let Some(agent_dir) = agent_dir.map(str::trim).filter(|value| !value.is_empty()) {
        upsert_environment_value(&mut environment, "PI_CODING_AGENT_DIR", agent_dir);
    }
    Ok(environment)
}

fn upsert_environment_value(
    environment: &mut Vec<(String, String)>,
    key: &str,
    value: &str,
) {
    if let Some((_, existing)) = environment
        .iter_mut()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
    {
        *existing = value.to_string();
    } else {
        environment.push((key.to_string(), value.to_string()));
    }
}

fn run_omp_model_list_command(
    mut command: std::process::Command,
    timeout: std::time::Duration,
) -> Result<CliCommandResult, WsErr> {
    command
        .args(["models", "--json"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    match run_command_with_timeout(command, timeout) {
        Ok(Some(output)) => Ok(output),
        Ok(None) => Err(err("Timed out while discovering Omp models via CLI.")),
        Err(error) => Err(err(format!("failed to execute omp models --json: {error}"))),
    }
}

fn omp_discovery_result_with_timeout(
    instance: &crate::provider_instances::ResolvedInstance,
    binary: &str,
    agent_dir: Option<&str>,
    timeout: std::time::Duration,
) -> Result<Value, WsErr> {
    let environment = omp_discovery_execution_environment(instance, agent_dir)?;
    let command =
        crate::acp_runner::provider_process_command_in_environment(binary, &environment, None);
    let output = run_omp_model_list_command(command, timeout)?;
    if output.code != 0 {
        return Err(err(format!(
            "omp models --json exited with code {}: {}",
            output.code,
            output.stderr.trim()
        )));
    }
    let models = parse_omp_models_output(&output.stdout);
    if models.is_empty() {
        return Err(err(
            "OMP model discovery returned no models. Run `omp` to authenticate so ~/.omp credentials exist.",
        ));
    }
    Ok(json!({"models": models, "source": "omp-cli", "cached": false}))
}

fn omp_discovery_result(
    instance: &crate::provider_instances::ResolvedInstance,
    binary: &str,
    agent_dir: Option<&str>,
) -> Result<Value, WsErr> {
    omp_discovery_result_with_timeout(
        instance,
        binary,
        agent_dir,
        std::time::Duration::from_millis(OMP_MODEL_DISCOVERY_TIMEOUT_MS),
    )
}

fn codex_discovery_result(payload: &Value) -> Result<Value, WsErr> {
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let models = crate::codex_runner::discover_models(cwd, instance_id)?;
    Ok(json!({
        "models": models,
        "source": "app-server",
        "cached": false,
    }))
}

fn pi_discovery_result(payload: &Value) -> Result<Value, WsErr> {
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let models = crate::pi_runner::discover_models(cwd, instance_id)?;
    Ok(json!({
        "models": models,
        "source": "cli-rpc",
        "cached": false,
    }))
}

fn commandcode_discovery_result(payload: &Value) -> Result<Value, WsErr> {
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    let instance = payload.get("instanceId").and_then(Value::as_str);
    let models = crate::commandcode_runner::discover_models(cwd, instance)?;
    Ok(json!({
        "models": models,
        "source": "commandcode.cli",
        "cached": false,
    }))
}

fn merge_opencode_models(server_models: Vec<Value>, cli_models: Vec<Value>) -> Vec<Value> {
    let mut models = server_models;
    for cli_model in cli_models {
        let slug = cli_model.get("slug").and_then(Value::as_str).unwrap_or("");
        if !slug.is_empty()
            && !models
                .iter()
                .any(|model| model.get("slug").and_then(Value::as_str) == Some(slug))
        {
            models.push(cli_model);
        }
    }
    models.sort_by(|a, b| {
        a.get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(b.get("name").and_then(Value::as_str).unwrap_or(""))
            .then(
                a.get("slug")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(b.get("slug").and_then(Value::as_str).unwrap_or("")),
            )
    });
    models
}

fn opencode_discovery_result(payload: &Value) -> Result<Value, WsErr> {
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    let instance_id = payload.get("instanceId").and_then(Value::as_str);
    let cli_result = discover_opencode_models(instance_id);
    let server_result =
        crate::opencode_runner::discover_server_models_for_instance(cwd, instance_id);
    match (server_result, cli_result) {
        (Ok(server_models), Ok(cli_models)) => Ok(json!({
            "models": merge_opencode_models(server_models, cli_models),
            "source": "opencode-cli",
            "cached": false,
            "degraded": false,
        })),
        (Ok(server_models), Err(_)) => Ok(json!({
            "models": server_models,
            "source": "opencode",
            "cached": false,
            "degraded": true,
        })),
        (Err(server_error), Ok(cli_models)) => Ok(json!({
            "models": cli_models,
            "source": "opencode-cli",
            "cached": false,
            "degraded": true,
            "serverError": server_error.0,
        })),
        (Err(server_error), Err(cli_error)) => Err(err(format!(
            "opencode model discovery failed: {}; {}",
            cli_error.0, server_error.0
        ))),
    }
}

/// Helpers for the upstream `provider.listModels` cache key. Instance provider
/// options override payload options using the same shallow replacement rules as
/// upstream discovery input resolution.
fn trim_option(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn config_trim(config: &Value, key: &str) -> Option<String> {
    trim_option(config.get(key).and_then(Value::as_str))
}

fn normalize_binary_path_override(provider: &str, value: Option<String>) -> Option<String> {
    let value = value?;
    let default = match provider {
        "codex" => "codex",
        "claudeAgent" => "claude",
        "cursor" => "cursor-agent",
        "devin" => "devin",
        "antigravity" => "agy",
        "grok" => "grok",
        "droid" => "droid",
        "opencode" => "opencode",
        "pi" => "pi",
        "omp" => "omp",
        _ => "",
    };
    if value == default { None } else { Some(value) }
}

fn hash_cache_component(value: &str) -> String {
    let mut hash = 0x811c9dc5u32;
    for unit in value.encode_utf16() {
        hash ^= u32::from(unit);
        hash = hash.wrapping_mul(0x01000193);
    }
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if hash == 0 {
        return "0".to_string();
    }
    let mut encoded = Vec::new();
    let mut value = hash;
    while value > 0 {
        encoded.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    encoded.reverse();
    String::from_utf8(encoded).unwrap_or_else(|_| "0".to_string())
}

fn environment_key_from_pairs(environment: &[(String, String)]) -> Value {
    if environment.is_empty() {
        return Value::Null;
    }
    let mut pairs = environment.to_vec();
    pairs.sort_by(|left, right| left.0.cmp(&right.0));
    Value::String(
        serde_json::to_string(
            &pairs
                .into_iter()
                .map(|(name, value)| json!([name, hash_cache_component(&value)]))
                .collect::<Vec<_>>(),
        )
        .unwrap_or_else(|_| "[]".to_string()),
    )
}

fn payload_environment(payload: &Value) -> Vec<(String, String)> {
    payload
        .get("environment")
        .and_then(Value::as_object)
        .map(|object| {
            object
                .iter()
                .filter_map(|(name, value)| {
                    value
                        .as_str()
                        .map(|value| (name.clone(), value.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn claude_runtime_version(instance_id: &str) -> Value {
    provider_statuses()
        .iter()
        .find(|status| {
            status.get("provider").and_then(Value::as_str) == Some("claudeAgent")
                && status
                    .get("instanceId")
                    .and_then(Value::as_str)
                    .unwrap_or("claudeAgent")
                    == instance_id
        })
        .and_then(|status| status.get("version").cloned())
        .unwrap_or(Value::Null)
}

fn path_with_separator(directory: &str, file: &str) -> String {
    if std::path::Path::new(file).is_absolute() {
        return file.to_string();
    }
    if directory.ends_with('\\') || directory.ends_with('/') {
        format!("{directory}{file}")
    } else {
        format!("{directory}{}{file}", std::path::MAIN_SEPARATOR)
    }
}

fn push_unique_path(paths: &mut Vec<String>, path: String) {
    if !paths.iter().any(|existing| existing == &path) {
        paths.push(path);
    }
}

fn metadata_time_ms(result: std::io::Result<std::time::SystemTime>) -> i64 {
    result
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn metadata_change_time_ms(metadata: &std::fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    metadata
        .ctime()
        .saturating_mul(1_000)
        .saturating_add(metadata.ctime_nsec() / 1_000_000)
}

#[cfg(not(unix))]
fn metadata_change_time_ms(metadata: &std::fs::Metadata) -> i64 {
    metadata_time_ms(metadata.created())
}

fn opencode_config_fingerprint(payload: &Value, instance: &crate::provider_instances::ResolvedInstance) -> Value {
    use sha2::Digest as _;

    let cwd = opencode_discovery_cwd(payload);
    let cwd = std::fs::canonicalize(&cwd)
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or(cwd);
    let Ok(environment) = provider_fingerprint_environment(instance) else {
        return Value::Null;
    };
    let env_value = |name: &str| -> Option<String> {
        environment
            .iter()
            .rev()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
            .filter(|value| !value.trim().is_empty())
    };
    let home = env_value("HOME")
        .map(|value| value.trim().to_string())
        .or_else(|| env_value("USERPROFILE").map(|value| value.trim().to_string()))
        .unwrap_or_else(crate::server_lifecycle::user_home_dir);
    let mut paths = Vec::new();
    let push_config_files = |paths: &mut Vec<String>, directory: String| {
        for file_name in ["opencode.json", "opencode.jsonc"] {
            push_unique_path(paths, path_with_separator(&directory, file_name));
        }
    };
    if let Some(config_file) = env_value("OPENCODE_CONFIG") {
        push_unique_path(&mut paths, path_with_separator(&cwd, config_file.trim()));
    }
    if let Some(config_dir) = env_value("OPENCODE_CONFIG_DIR") {
        let directory = path_with_separator(&cwd, config_dir.trim());
        push_config_files(&mut paths, directory);
    }
    let config_root = env_value("XDG_CONFIG_HOME")
        .map(|value| path_with_separator(&cwd, value.trim()))
        .unwrap_or_else(|| path_with_separator(&home, ".config"));
    let global_dir = path_with_separator(&config_root, "opencode");
    push_config_files(&mut paths, global_dir.clone());
    push_unique_path(&mut paths, path_with_separator(&global_dir, "config.json"));
    push_config_files(&mut paths, path_with_separator(&home, ".opencode"));
    let disable_project = env_value("OPENCODE_DISABLE_PROJECT_CONFIG")
        .map(|value| matches!(value.to_ascii_lowercase().as_str(), "1" | "true"))
        .unwrap_or(false);
    if !disable_project {
        let mut directory = std::path::PathBuf::from(&cwd);
        loop {
            let directory_text = directory.to_string_lossy().to_string();
            push_config_files(&mut paths, directory_text.clone());
            push_config_files(&mut paths, path_with_separator(&directory_text, ".opencode"));
            if !directory.pop() {
                break;
            }
        }
    }
    let mut stamps = Vec::new();
    for path in paths {
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        stamps.push(json!([
            path,
            metadata.len(),
            metadata_time_ms(metadata.modified()),
            metadata_change_time_ms(&metadata),
        ]));
    }
    if stamps.is_empty() {
        return Value::Null;
    }
    let serialized = serde_json::to_string(&stamps).unwrap_or_else(|_| "[]".to_string());
    let digest = sha2::Sha256::digest(serialized.as_bytes());
    Value::String(format!("{digest:x}"))
}

#[derive(Default)]
struct DiscoveryKeyInput {
    binary_path: Option<String>,
    home_path: Option<String>,
    shadow_home_path: Option<String>,
    account_id: Option<String>,
    api_endpoint: Option<String>,
    agent_dir: Option<String>,
    server_url: Option<String>,
    server_password: Option<String>,
    experimental_web_sockets: bool,
    environment: Vec<(String, String)>,
    environment_defined: bool,
    cwd: Option<String>,
}

fn payload_option(payload: &Value, key: &str) -> Option<String> {
    trim_option(payload.get(key).and_then(Value::as_str))
}

fn clear_discovery_key_option(input: &mut DiscoveryKeyInput, key: &str) {
    match key {
        "binaryPath" => input.binary_path = None,
        "homePath" => input.home_path = None,
        "shadowHomePath" => input.shadow_home_path = None,
        "accountId" => input.account_id = None,
        "apiEndpoint" => input.api_endpoint = None,
        "agentDir" => input.agent_dir = None,
        "serverUrl" => input.server_url = None,
        "serverPassword" => input.server_password = None,
        "experimentalWebSockets" => input.experimental_web_sockets = false,
        "environment" => {
            input.environment.clear();
            input.environment_defined = false;
        }
        _ => {}
    }
}

fn dedupe_environment_pairs(environment: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut order = Vec::new();
    let mut values = std::collections::HashMap::new();
    for (name, value) in environment {
        if !values.contains_key(&name) {
            order.push(name.clone());
        }
        values.insert(name, value);
    }
    order
        .into_iter()
        .filter_map(|name| values.get(&name).map(|value| (name, value.clone())))
        .collect()
}

fn cache_os_home() -> Option<String> {
    std::env::var("HOME")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("USERPROFILE")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
}

fn expand_cache_home_path(input: &str) -> String {
    let Some(home) = cache_os_home() else {
        return input.to_string();
    };
    if input == "~" {
        return home;
    }
    if let Some(rest) = input.strip_prefix("~/").or_else(|| input.strip_prefix("~\\")) {
        return std::path::Path::new(&home).join(rest).to_string_lossy().to_string();
    }
    input.to_string()
}

fn opencode_discovery_cwd(payload: &Value) -> String {
    let cwd = payload_option(payload, "cwd").or_else(|| {
        std::env::current_dir()
            .ok()
            .map(|path| path.to_string_lossy().to_string())
    });
    cwd.map(|cwd| expand_cache_home_path(&cwd))
        .unwrap_or_else(|| "/".to_string())
}

fn discovery_key_input(
    payload: &Value,
    instance: &crate::provider_instances::ResolvedInstance,
) -> DiscoveryKeyInput {
    let provider = instance.driver.as_str();
    let config = &instance.config;
    let replace_payload_options = payload.get("instanceId").and_then(Value::as_str).is_some()
        || provider == "pi";
    let mut input = DiscoveryKeyInput {
        binary_path: payload_option(payload, "binaryPath"),
        home_path: payload_option(payload, "homePath"),
        shadow_home_path: payload_option(payload, "shadowHomePath"),
        account_id: payload_option(payload, "accountId"),
        api_endpoint: payload_option(payload, "apiEndpoint"),
        agent_dir: payload_option(payload, "agentDir"),
        server_url: payload_option(payload, "serverUrl"),
        server_password: payload_option(payload, "serverPassword"),
        experimental_web_sockets: payload
            .get("experimentalWebSockets")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        environment: payload_environment(payload),
        environment_defined: payload
            .get("environment")
            .is_some_and(Value::is_object),
        cwd: payload_option(payload, "cwd"),
    };
    if replace_payload_options {
        let keys: &[&str] = match provider {
            "codex" => &["binaryPath", "homePath", "shadowHomePath", "accountId", "environment"],
            "claudeAgent" => &["binaryPath", "homePath", "environment"],
            "cursor" => &["binaryPath", "apiEndpoint", "environment"],
            "devin" | "antigravity" | "grok" | "droid" => &["binaryPath", "environment"],
            "opencode" => &[
                "binaryPath",
                "serverUrl",
                "serverPassword",
                "experimentalWebSockets",
                "environment",
            ],
            "pi" | "omp" => &["binaryPath", "agentDir", "environment"],
            _ => &["binaryPath", "environment"],
        };
        for key in keys {
            clear_discovery_key_option(&mut input, key);
        }
    }

    if let Some(binary_path) = normalize_binary_path_override(
        provider,
        config_trim(config, "binaryPath"),
    ) {
        input.binary_path = Some(binary_path);
    }
    let profile_dir = config_trim(config, "profileDir");
    match provider {
        "codex" => {
            if let Some(home_path) = config_trim(config, "homePath").or_else(|| profile_dir.clone()) {
                input.home_path = Some(home_path);
            }
            if let Some(shadow_home_path) = config_trim(config, "shadowHomePath") {
                input.shadow_home_path = Some(shadow_home_path);
            }
            let shadow_home = input.shadow_home_path.is_some();
            if let Some(account_id) = config_trim(config, "accountId").or_else(|| {
                if !instance.is_default && !shadow_home {
                    Some(instance.instance_id.clone())
                } else {
                    None
                }
            }) {
                input.account_id = Some(account_id);
            }
        }
        "claudeAgent" => {
            if let Some(home_path) = config_trim(config, "homePath") {
                input.home_path = Some(home_path);
            }
        }
        "cursor" => {
            if let Some(api_endpoint) = config_trim(config, "apiEndpoint") {
                input.api_endpoint = Some(api_endpoint);
            }
        }
        "opencode" => {
            if let Some(server_url) = config_trim(config, "serverUrl") {
                input.server_url = Some(server_url);
            }
            if let Some(server_password) = config_trim(config, "serverPassword") {
                input.server_password = Some(server_password);
            }
            if config
                .get("experimentalWebSockets")
                .and_then(Value::as_bool)
                == Some(true)
            {
                input.experimental_web_sockets = true;
            }
        }
        "pi" | "omp" => {
            if let Some(agent_dir) = config_trim(config, "agentDir").or_else(|| profile_dir.clone()) {
                input.agent_dir = Some(agent_dir);
            }
        }
        _ => {}
    }
    let claude_directory_environment = provider == "claudeAgent"
        && (config_trim(config, "configDir").is_some()
            || config_trim(config, "secureStorageDir").is_some());
    if instance.has_environment
        || !instance.environment.is_empty()
        || claude_directory_environment
    {
        input.environment = dedupe_environment_pairs(
            crate::provider_instances::instance_start_environment(instance),
        );
        input.environment_defined = true;
    }

    if provider == "antigravity" {
        input.cwd = None;
    } else if provider == "opencode" {
        input.cwd = Some(opencode_discovery_cwd(payload));
    }
    input
}

fn provider_model_cache_key(payload: &Value, instance: &crate::provider_instances::ResolvedInstance) -> String {
    let provider = instance.driver.as_str();
    let input = discovery_key_input(payload, instance);
    let mut fields = vec![
        json!(provider),
        json!(instance.instance_id),
        input.binary_path.map(Value::from).unwrap_or(Value::Null),
        input.home_path.map(Value::from).unwrap_or(Value::Null),
        input.shadow_home_path.map(Value::from).unwrap_or(Value::Null),
        input.account_id.map(Value::from).unwrap_or(Value::Null),
        input.api_endpoint.map(Value::from).unwrap_or(Value::Null),
        input.agent_dir.map(Value::from).unwrap_or(Value::Null),
        input.server_url.map(Value::from).unwrap_or(Value::Null),
        input.server_password
            .as_deref()
            .map(hash_cache_component)
            .map(Value::from)
            .unwrap_or(Value::Null),
        json!(input.experimental_web_sockets),
        environment_key_from_pairs(&input.environment),
        input.cwd.map(Value::from).unwrap_or(Value::Null),
    ];
    if provider == "claudeAgent" {
        fields.push(claude_runtime_version(&instance.instance_id));
    }
    if provider == "opencode" {
        fields.push(opencode_config_fingerprint(payload, instance));
    }
    serde_json::to_string(&Value::Array(fields)).unwrap_or_else(|_| "[]".to_string())
}

fn omp_account_cache_scope(input: &DiscoveryKeyInput, instance_id: &str) -> String {
    use sha2::Digest as _;

    let instance_id = instance_id.trim();
    if !input.environment_defined && instance_id == "omp" {
        return String::new();
    }
    let mut entries = input.environment.clone();
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    let payload = json!([
        instance_id,
        entries
            .iter()
            .map(|(name, value)| json!([name, value]))
            .collect::<Vec<_>>()
    ]);
    let serialized = serde_json::to_string(&payload).unwrap_or_else(|_| "[]".to_string());
    let digest = sha2::Sha256::digest(serialized.as_bytes());
    format!("{digest:x}")
}

#[cfg(test)]
fn omp_model_cache_key(
    payload: &Value,
    instance: &crate::provider_instances::ResolvedInstance,
) -> String {
    let input = discovery_key_input(payload, instance);
    omp_model_cache_key_from_input(&input, &instance.instance_id)
}

fn omp_model_cache_key_from_input(input: &DiscoveryKeyInput, instance_id: &str) -> String {
    let scope = omp_account_cache_scope(input, instance_id);
    let binary_path = omp_discovery_binary(input);
    let agent_dir = input.agent_dir.clone().unwrap_or_default();
    format!("{binary_path}\0{agent_dir}\0{scope}")
}

/// Upstream listModels/`resolveOmpCliBinaryPath` default: the trimmed
/// configured override, then `omp`.
fn omp_discovery_binary(input: &DiscoveryKeyInput) -> String {
    input
        .binary_path
        .clone()
        .unwrap_or_else(|| "omp".to_string())
}

/// Upstream OMP command key:
/// `binaryPath\0agentDir\0cwd\0ompAccountCacheScope`. Commands are cwd-scoped
/// (the ACP session starts in that directory) while the model catalog is not.
fn omp_command_cache_key(input: &DiscoveryKeyInput, instance_id: &str) -> String {
    let scope = omp_account_cache_scope(input, instance_id);
    let binary_path = omp_discovery_binary(input);
    let agent_dir = input.agent_dir.clone().unwrap_or_default();
    let cwd = input.cwd.clone().unwrap_or_default();
    format!("{binary_path}\0{agent_dir}\0{cwd}\0{scope}")
}

fn trim_non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// `nodePath.resolve` for the cwd boundary: absolute inputs pass through and
/// relative inputs resolve against the process working directory.
fn resolve_absolute_discovery_path(value: &str) -> String {
    let path = std::path::Path::new(value);
    if path.is_absolute() {
        return path.to_string_lossy().into_owned();
    }
    std::path::absolute(path)
        .map(|absolute| absolute.to_string_lossy().into_owned())
        .unwrap_or_else(|_| value.to_string())
}

#[cfg(windows)]
fn windows_wsl_unc_linux_path(value: &str) -> Option<(String, String)> {
    let trimmed = value.trim();
    let rest = trimmed.strip_prefix(r"\\")?;
    let (root, after_root) = rest.split_once('\\')?;
    if !root.eq_ignore_ascii_case("wsl.localhost") && !root.eq_ignore_ascii_case("wsl$") {
        return None;
    }
    let (distribution, suffix) = match after_root.split_once('\\') {
        Some((distribution, suffix)) => (distribution, suffix),
        None => (after_root, ""),
    };
    let distribution = distribution.trim();
    if distribution.is_empty() {
        return None;
    }
    let mut linux_path = String::from("/");
    linux_path.push_str(
        &suffix
            .split('\\')
            .filter(|segment| !segment.is_empty())
            .collect::<Vec<_>>()
            .join("/"),
    );
    Some((distribution.to_string(), linux_path))
}

/// Upstream `resolveExecutionWorkingDirectory`: protocol cwd for a Windows WSL
/// UNC workspace is the distribution's Linux path; other hosts leave it alone.
fn execution_working_directory(cwd: &str) -> String {
    #[cfg(windows)]
    {
        if let Some((_, linux_path)) = windows_wsl_unc_linux_path(cwd) {
            return linux_path;
        }
    }
    cwd.to_string()
}

/// Upstream `resolveAcpSessionCwd` fallback order: explicit input, then
/// session cwd, then server cwd, then the home directory. Returns `None` when
/// nothing is configured so discovery rejects instead of spawning in "".
fn resolve_acp_session_cwd_path(
    input_cwd: Option<&str>,
    session_cwd: Option<&str>,
    server_cwd: Option<&str>,
    home_dir: Option<&str>,
) -> Option<String> {
    let candidate = trim_non_empty(input_cwd)
        .or_else(|| trim_non_empty(session_cwd))
        .or_else(|| trim_non_empty(server_cwd))
        .or_else(|| trim_non_empty(home_dir))?;
    Some(resolve_absolute_discovery_path(candidate))
}

/// Upstream `resolveOmpSessionCwd` -> `resolveAcpSessionCwd`: the resolved
/// session cwd after `resolveExecutionWorkingDirectory` normalization.
fn resolve_acp_session_cwd(
    input_cwd: Option<&str>,
    session_cwd: Option<&str>,
    server_cwd: Option<&str>,
    home_dir: Option<&str>,
) -> Option<String> {
    resolve_acp_session_cwd_path(input_cwd, session_cwd, server_cwd, home_dir)
        .map(|cwd| execution_working_directory(&cwd))
}

/// Command discovery has two cwds, matching upstream: the child process and
/// the discovery cache key use the resolved Windows path, while the ACP
/// `session/new` payload uses the normalized protocol path.
fn omp_command_discovery_cwds(payload: &Value) -> Option<(String, String)> {
    let server_cwd = std::env::current_dir()
        .ok()
        .map(|path| path.to_string_lossy().into_owned());
    let home_dir = crate::server_lifecycle::user_home_dir();
    let input_cwd = payload.get("cwd").and_then(Value::as_str);
    let cwd = resolve_acp_session_cwd_path(
        input_cwd,
        None,
        server_cwd.as_deref(),
        Some(&home_dir),
    )?;
    let protocol_cwd = resolve_acp_session_cwd(
        input_cwd,
        None,
        server_cwd.as_deref(),
        Some(&home_dir),
    )?;
    Some((cwd, protocol_cwd))
}

fn omp_command_discovery_result_with_cache<F>(
    cache: &std::sync::Mutex<OmpDiscoveryCache>,
    payload: &Value,
    instance: &crate::provider_instances::ResolvedInstance,
    discover: F,
) -> Result<Value, WsErr>
where
    F: FnOnce(&str, &str, &str, Option<&str>) -> Result<Vec<Value>, WsErr>,
{
    let force_reload = payload
        .get("forceReload")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (cwd, protocol_cwd) = omp_command_discovery_cwds(payload).ok_or_else(|| {
        err("cwd is required and no server cwd fallback is available.")
    })?;
    let mut input = discovery_key_input(payload, instance);
    input.cwd = Some(cwd.clone());
    let cache_key = omp_command_cache_key(&input, &instance.instance_id);
    if let Some(cached) = lookup_omp_discovery_cache(cache, &cache_key, force_reload) {
        return Ok(cached);
    }
    let binary = omp_discovery_binary(&input);
    let agent_dir = input.agent_dir.clone();
    let _guard = acquire_omp_discovery_lock();
    // A concurrent miss for the same or another OMP key may have populated the
    // cache while this caller waited for the shared discovery lock.
    if let Some(cached) = lookup_omp_discovery_cache(cache, &cache_key, force_reload) {
        return Ok(cached);
    }
    let commands = discover(&cwd, &protocol_cwd, &binary, agent_dir.as_deref())?;
    let has_commands = !commands.is_empty();
    let result = json!({
        "commands": commands,
        "source": "omp-acp",
        "cached": false,
    });
    // Upstream never caches an empty OMP command list: a slow first advertise
    // would otherwise pin "no slash commands" for the whole TTL.
    if has_commands {
        store_omp_discovery_cache_entry(cache, &cache_key, &result);
    }
    Ok(result)
}

/// Upstream OMP model discovery: one five-minute adapter cache with no
/// adapter-level forceReload bypass (`refresh` is a shared-service concern
/// that OMP bypasses completely), serialized through the same discovery lock
/// as command discovery.
fn omp_model_discovery_result_with_cache<F>(
    cache: &std::sync::Mutex<OmpDiscoveryCache>,
    payload: &Value,
    instance: &crate::provider_instances::ResolvedInstance,
    discover: F,
) -> Result<Value, WsErr>
where
    F: FnOnce(&str, Option<&str>) -> Result<Value, WsErr>,
{
    let input = discovery_key_input(payload, instance);
    let cache_key = omp_model_cache_key_from_input(&input, &instance.instance_id);
    if let Some(cached) = lookup_omp_discovery_cache(cache, &cache_key, false) {
        return Ok(cached);
    }
    let binary = omp_discovery_binary(&input);
    let agent_dir = input.agent_dir.clone();
    let _guard = acquire_omp_discovery_lock();
    if let Some(cached) = lookup_omp_discovery_cache(cache, &cache_key, false) {
        return Ok(cached);
    }
    let result = discover(&binary, agent_dir.as_deref())?;
    store_omp_discovery_cache_entry(cache, &cache_key, &result);
    Ok(result)
}

fn dynamic_discovery_result(
    provider: &str,
    payload: &Value,
    instance: &crate::provider_instances::ResolvedInstance,
) -> Option<Result<Value, WsErr>> {
    // OMP owns separate bounded discovery caches upstream instead of the
    // generic hash map used by the other providers.
    if provider == "omp" {
        return Some(omp_model_discovery_result_with_cache(
            omp_model_discovery_cache(),
            payload,
            instance,
            |binary, agent_dir| omp_discovery_result(instance, binary, agent_dir),
        ));
    }
    let force_reload = payload
        .get("forceReload")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    let instance_key = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(provider);
    let cache_key = format!("models:{provider}:{instance_key}:{cwd}");
    if let Some(cached) = cached_discovery(&cache_key, force_reload) {
        return Some(Ok(cached));
    }
    let result = dynamic_discovery_result_uncached(provider, payload)?;
    if let Ok(value) = &result {
        store_discovery(&cache_key, value);
    }
    Some(result)
}

fn dynamic_discovery_result_uncached(
    provider: &str,
    payload: &Value,
) -> Option<Result<Value, WsErr>> {
    match provider {
        "opencode" => Some(opencode_discovery_result(payload)),
        "pi" => Some(pi_discovery_result(payload)),
        "commandcode" => Some(commandcode_discovery_result(payload)),
        "codex" => Some(codex_discovery_result(payload)),
        "devin" => Some(Ok(devin_discovery_result_for_instance(
            payload.get("instanceId").and_then(Value::as_str).filter(|value| !value.is_empty()),
        ))),
        "devinCloud" => Some(Ok(json!({
            "models": [{"slug":"account-default","name":"Account default"}],
            "source": "devin-cloud.static",
            "cached": false
        }))),
        "grok" => Some(grok_discovery_result(
            payload.get("instanceId").and_then(Value::as_str).filter(|value| !value.is_empty()),
        )),
        "antigravity" => {
            let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
            let instance_id = payload
                .get("instanceId")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty());
            Some(match crate::acp_runner::discover_antigravity_models(cwd, instance_id) {
                Ok(result) => Ok(result),
                Err(_) => antigravity_discovery_result(instance_id),
            })
        }
        "copilot" => {
            let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
            Some(crate::acp_runner::discover_copilot_models(cwd))
        }
        "acp" => {
            let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
            Some(crate::acp_runner::discover_generic_acp_models(
                cwd,
                payload
                    .get("instanceId")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty()),
            ))
        }
        "cursor" => {
            let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
            let instance_id = payload
                .get("instanceId")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty());
            Some(match crate::acp_runner::discover_cursor_models(cwd, instance_id) {
                Ok(result) => Ok(result),
                Err(_) => cursor_discovery_result(instance_id),
            })
        }
        "droid" => {
            let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
            let instance_id = payload
                .get("instanceId")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty());
            Some(crate::acp_runner::discover_droid_models(cwd, instance_id))
        }
        "claudeAgent" => {
            let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
            let instance_id = payload
                .get("instanceId")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty());
            Some(crate::claude_runner::discover_model_catalog_for_instance(cwd, instance_id).map(|catalog| {
                json!({
                    "models": catalog.get("models").cloned().unwrap_or(json!([])),
                    "source": "sdk",
                    "cached": false,
                })
            }))
        }
        _ => None,
    }
}


fn discovery_instance(payload: &Value, provider: &str) -> Result<crate::provider_instances::ResolvedInstance, WsErr> {
    let settings = crate::server_settings::current();
    crate::provider_instances::resolve_discovery_instance(
        &settings,
        provider,
        payload
            .get("instanceId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty()),
    )
    .map_err(err)
}

fn list_models(payload: &Value) -> Result<Value, WsErr> {
    let provider = payload
        .get("provider")
        .and_then(|v| v.as_str())
        .map(canonical_provider_status_driver)
        .unwrap_or_default();
    if provider.is_empty() {
        return Err(err("provider is required"));
    }
    let resolved_instance = discovery_instance(payload, &provider)?;
    if !resolved_instance.enabled {
        return Ok(json!({
            "models": [],
            "source": "disabled",
            "cached": false,
        }));
    }
    let refresh = match payload.get("refresh") {
        None => None,
        Some(value) if value.as_str() == Some("if-stale") => Some("if-stale"),
        Some(value) if value.as_str() == Some("now") => Some("now"),
        Some(_) => {
            return Err(err(
                "provider.listModels refresh must be \"if-stale\" or \"now\"",
            ));
        }
    };
    // OMP owns its five-minute adapter cache upstream and deliberately bypasses
    // the shared thirty-minute/persisted catalog cache.
    if provider == "omp" {
        if let Some(result) = dynamic_discovery_result(&provider, payload, &resolved_instance) {
            return result;
        }
        return Err(err("OMP model discovery is unsupported"));
    }

    let cache_key = provider_model_cache_key(payload, &resolved_instance);
    let discovery_provider = provider.clone();
    let discovery_payload = payload.clone();
    let missing_error = format!("no cached model catalog for {provider}/{}", resolved_instance.instance_id);
    crate::provider_model_cache::lookup_shared(
        &cache_key,
        Box::new(move || {
            dynamic_discovery_result_uncached(&discovery_provider, &discovery_payload)
                .unwrap_or_else(|| Err(err(missing_error.clone())))
                .map_err(|error| error.0)
        }),
        refresh,
    )
    .map_err(err)
}

fn composer_capabilities(payload: &Value) -> Result<Value, WsErr> {
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .ok_or_else(|| err("provider is required"))?;
    // Mirrors the static capability declarations in the upstream provider
    // adapters. Optional compaction/import fields are omitted by some older
    // adapters upstream; exposing false here is equivalent for clients.
    let caps = match provider {
        "antigravity" => {
            json!({"provider":provider,"supportsSkillMentions":true,"supportsSkillDiscovery":true,"supportsNativeSlashCommandDiscovery":false,"supportsPluginMentions":false,"supportsPluginDiscovery":false,"supportsRuntimeModelList":true,"supportsThreadCompaction":false,"supportsThreadImport":false})
        }
        "claudeAgent" => {
            json!({"provider":provider,"supportsSkillMentions":false,"supportsSkillDiscovery":false,"supportsNativeSlashCommandDiscovery":true,"supportsPluginMentions":false,"supportsPluginDiscovery":false,"supportsRuntimeModelList":true,"supportsThreadCompaction":true,"supportsThreadImport":true})
        }
        "codex" => {
            json!({"provider":provider,"supportsSkillMentions":true,"supportsSkillDiscovery":true,"supportsNativeSlashCommandDiscovery":false,"supportsPluginMentions":true,"supportsPluginDiscovery":true,"supportsRuntimeModelList":true,"supportsThreadCompaction":true,"supportsThreadImport":true})
        }
        "cursor" => {
            json!({"provider":provider,"supportsSkillMentions":true,"supportsSkillDiscovery":true,"supportsNativeSlashCommandDiscovery":false,"supportsPluginMentions":false,"supportsPluginDiscovery":false,"supportsRuntimeModelList":true,"supportsThreadCompaction":false,"supportsThreadImport":true})
        }
        "acp" => {
            json!({"provider":provider,"supportsSkillMentions":false,"supportsSkillDiscovery":false,"supportsNativeSlashCommandDiscovery":true,"supportsPluginMentions":false,"supportsPluginDiscovery":false,"supportsRuntimeModelList":true,"supportsThreadCompaction":false,"supportsThreadImport":false})
        }
        "copilot" => {
            json!({"provider":provider,"supportsSkillMentions":true,"supportsSkillDiscovery":true,"supportsNativeSlashCommandDiscovery":false,"supportsPluginMentions":false,"supportsPluginDiscovery":false,"supportsRuntimeModelList":true,"supportsThreadCompaction":false,"supportsThreadImport":true})
        }
        "devin" => {
            json!({"provider":provider,"supportsSkillMentions":false,"supportsSkillDiscovery":false,"supportsNativeSlashCommandDiscovery":true,"supportsPluginMentions":false,"supportsPluginDiscovery":false,"supportsRuntimeModelList":true,"supportsThreadCompaction":true,"supportsThreadImport":false})
        }
        "devinCloud" => {
            json!({"provider":provider,"supportsSkillMentions":false,"supportsSkillDiscovery":false,"supportsNativeSlashCommandDiscovery":false,"supportsPluginMentions":false,"supportsPluginDiscovery":false,"supportsRuntimeModelList":true,"supportsThreadCompaction":true,"supportsThreadImport":false})
        }
        "droid" => {
            json!({"provider":provider,"supportsSkillMentions":false,"supportsSkillDiscovery":false,"supportsNativeSlashCommandDiscovery":true,"supportsPluginMentions":true,"supportsPluginDiscovery":true,"supportsRuntimeModelList":true,"supportsThreadCompaction":false,"supportsThreadImport":true})
        }
        "grok" => {
            json!({"provider":provider,"supportsSkillMentions":false,"supportsSkillDiscovery":false,"supportsNativeSlashCommandDiscovery":false,"supportsPluginMentions":false,"supportsPluginDiscovery":false,"supportsRuntimeModelList":true,"supportsThreadCompaction":true,"supportsThreadImport":false})
        }
        "omp" => {
            json!({"provider":provider,"supportsSkillMentions":false,"supportsSkillDiscovery":false,"supportsNativeSlashCommandDiscovery":true,"supportsPluginMentions":false,"supportsPluginDiscovery":false,"supportsRuntimeModelList":true,"supportsThreadCompaction":false,"supportsThreadImport":true})
        }
        "opencode" => {
            json!({"provider":provider,"supportsSkillMentions":false,"supportsSkillDiscovery":false,"supportsNativeSlashCommandDiscovery":true,"supportsPluginMentions":false,"supportsPluginDiscovery":false,"supportsRuntimeModelList":true,"supportsThreadCompaction":true,"supportsThreadImport":true})
        }
        "pi" => {
            json!({"provider":provider,"supportsSkillMentions":true,"supportsSkillDiscovery":true,"supportsNativeSlashCommandDiscovery":true,"supportsPluginMentions":false,"supportsPluginDiscovery":false,"supportsRuntimeModelList":true,"supportsThreadCompaction":true,"supportsThreadImport":false})
        }
        "commandcode" => {
            json!({"provider":provider,"supportsSkillMentions":false,"supportsSkillDiscovery":false,"supportsNativeSlashCommandDiscovery":false,"supportsPluginMentions":false,"supportsPluginDiscovery":false,"supportsRuntimeModelList":true,"supportsThreadCompaction":false,"supportsThreadImport":false})
        }
        _ => return Err(err(format!("unsupported provider '{provider}'"))),
    };
    Ok(caps)
}

fn list_agents(payload: &Value) -> Result<Value, WsErr> {
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .ok_or_else(|| err("provider is required"))?;
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    let resolved_instance = discovery_instance(payload, provider)?;
    if !resolved_instance.enabled {
        return Ok(json!({"agents": [], "source": "disabled", "cached": false}));
    }
    if provider == "opencode" {
        if let Some(thread_id) = payload.get("threadId").and_then(Value::as_str) {
            if let Some(agents) = crate::opencode_runner::discover_agents(thread_id, cwd)? {
                return Ok(json!({
                    "agents": agents,
                    "source": "server",
                    "cached": false,
                }));
            }
        }
        let instance_id = payload.get("instanceId").and_then(Value::as_str);
        let agents = crate::opencode_runner::discover_server_agents_for_instance(cwd, instance_id)?;
        return Ok(json!({
            "agents": agents,
            "source": "opencode",
            "cached": false,
        }));
    }
    if provider == "claudeAgent" {
        let discovery_key = crate::claude_runner::agent_discovery_key_for_input(Some(
            resolved_instance.instance_id.as_str(),
        ));
        if let Some(cached) = crate::claude_runner::cached_claude_agents(&discovery_key) {
            return Ok(cached);
        }
        // `supportedAgents()` is initialization metadata upstream, but the
        // adapter still reads it asynchronously and answers pending first.
        // Fill that cache only from a live session; never cold-spawn here.
        crate::claude_runner::discover_and_cache_live_agents(&discovery_key);
        return Ok(json!({"agents": [], "source": "pending", "cached": false}));
    }
    Ok(json!({"agents": [], "source": "unsupported", "cached": false}))
}

fn claude_artifacts_enabled() -> bool {
    crate::server_settings::current()
        .pointer("/providers/claudeAgent/enableArtifacts")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn claude_artifacts_state_with_tools(
    enable_artifacts: bool,
    commands: &[Value],
    init_tool_names: Option<&[String]>,
) -> &'static str {
    if !enable_artifacts {
        return "disabled";
    }
    // Live sessions expose the actual tool list. `/slides` remains the cold
    // discovery probe because a process that has not started a turn has no
    // tool list yet, upstream `resolveClaudeArtifactsState`.
    if let Some(tool_names) = init_tool_names {
        return if tool_names.iter().any(|tool| tool == "Artifact") {
            "available"
        } else {
            "unavailable"
        };
    }
    if commands
        .iter()
        .any(|command| command.get("name").and_then(Value::as_str) == Some("slides"))
    {
        "available"
    } else {
        "unavailable"
    }
}

fn claude_artifacts_state(enable_artifacts: bool, commands: &[Value]) -> &'static str {
    claude_artifacts_state_with_tools(enable_artifacts, commands, None)
}

fn claude_commands_with_artifact_rows(commands: &[Value], artifacts: &str) -> Vec<Value> {
    let mut out = commands.to_vec();
    // Claude hides these commands while the Artifact tool is off. Keep rows
    // for them so the composer can explain the state instead of losing the
    // feature silently, upstream `mapSupportedCommands`.
    if artifacts != "available" {
        for (name, description) in [
            ("design", "Make a new Design artifact from a brief"),
            ("slides", "Make a new Slides deck artifact from a brief"),
        ] {
            if !out
                .iter()
                .any(|command| command.get("name").and_then(Value::as_str) == Some(name))
            {
                out.push(json!({"name": name, "description": description}));
            }
        }
    }
    out
}

fn list_commands(payload: &Value) -> Result<Value, WsErr> {
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .ok_or_else(|| err("provider is required"))?;
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    let resolved_instance = discovery_instance(payload, provider)?;
    if !resolved_instance.enabled {
        return Ok(json!({"commands": [], "source": "disabled", "cached": false}));
    }
    if provider == "pi" {
        return Ok(json!({
            "commands": crate::pi_runner::discover_commands(
                cwd,
                Some(resolved_instance.instance_id.as_str()),
            )?,
            "source": "cli-rpc",
            "cached": false,
        }));
    }
    if provider == "opencode" {
        if let Some(thread_id) = payload.get("threadId").and_then(Value::as_str) {
            if let Some(commands) = crate::opencode_runner::discover_commands(thread_id, cwd)? {
                return Ok(json!({
                    "commands": commands,
                    "source": "server",
                    "cached": false,
                }));
            }
        }
        return Ok(json!({"commands": [], "source": "cold-or-unsupported", "cached": false}));
    }
    if provider == "claudeAgent" {
        let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
        let enable_artifacts = claude_artifacts_enabled();
        let instance_id = Some(resolved_instance.instance_id.as_str());
        let thread_id = payload.get("threadId").and_then(Value::as_str);
        let force_reload = payload
            .get("forceReload")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let discovery_key = crate::claude_runner::command_discovery_key_for_input(instance_id, cwd);
        let cache_key = format!("commands:claudeAgent:{}:{}", enable_artifacts, discovery_key);
        if let Some(live) = crate::claude_runner::discover_live_commands(
            thread_id,
            instance_id,
            cwd,
            enable_artifacts,
        ) {
            let artifacts = claude_artifacts_state_with_tools(
                live.artifacts_enabled,
                &live.commands,
                live.init_tool_names.as_deref(),
            );
            let result = json!({
                "commands": claude_commands_with_artifact_rows(&live.commands, artifacts),
                "artifacts": artifacts,
                "source": "claudeAgent",
                "cached": false,
            });
            // Cache under the flag this process was spawned with, not the
            // current setting, upstream pre-toggle cache isolation.
            let live_cache_key = format!(
                "commands:claudeAgent:{}:{}",
                live.artifacts_enabled, discovery_key
            );
            store_discovery_permanently(&live_cache_key, &result);
            return Ok(result);
        }
        if let Some(cached) = cached_discovery(&cache_key, force_reload) {
            return Ok(cached);
        }
        let catalog = crate::claude_runner::discover_catalog_for_instance_with_artifacts(
            cwd,
            instance_id,
            Some(enable_artifacts),
        )?;
        let discovered = catalog
            .get("commands")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let artifacts = claude_artifacts_state(enable_artifacts, &discovered);
        let result = json!({
            "commands": claude_commands_with_artifact_rows(&discovered, artifacts),
            "artifacts": artifacts,
            "source": "sdk",
            "cached": false,
        });
        if result
            .get("commands")
            .and_then(Value::as_array)
            .is_some_and(|commands| !commands.is_empty())
        {
            store_discovery_permanently(&cache_key, &result);
        }
        return Ok(result);
    }
    if provider == "omp" {
        return omp_command_discovery_result_with_cache(
            omp_command_discovery_cache(),
            payload,
            &resolved_instance,
            |cwd, protocol_cwd, binary, agent_dir| {
                let agent_dir_environment = agent_dir
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(|value| {
                        vec![("PI_CODING_AGENT_DIR".to_string(), value.to_string())]
                    })
                    .unwrap_or_default();
                crate::acp_runner::discover_acp_commands_with_overrides(
                    "omp",
                    cwd,
                    Some(protocol_cwd),
                    Some(resolved_instance.instance_id.as_str()),
                    Some(binary),
                    &agent_dir_environment,
                )
            },
        );
    }
    if matches!(provider, "devin" | "droid" | "antigravity") {
        let force_reload = payload
            .get("forceReload")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let cache_key = format!(
            "commands:{provider}:{}:{cwd}",
            resolved_instance.instance_id
        );
        if let Some(cached) = cached_discovery(&cache_key, force_reload) {
            return Ok(cached);
        }
        let source = format!("{provider}-acp");
        let result = json!({
            "commands": crate::acp_runner::discover_acp_commands(
                provider,
                cwd,
                Some(resolved_instance.instance_id.as_str()),
            )?,
            "source": source,
            "cached": false,
        });
        // Upstream never caches an empty command list: a slow first advertise
        // would otherwise pin "no slash commands" for the whole TTL.
        if result
            .get("commands")
            .and_then(Value::as_array)
            .is_some_and(|c| !c.is_empty())
        {
            store_discovery(&cache_key, &result);
        }
        return Ok(result);
    }
    Ok(json!({"commands": [], "source": "unsupported", "cached": false}))
}

fn prewarm_thread(payload: &Value) -> Result<Value, WsErr> {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .ok_or_else(|| err("threadId is required"))?;
    let provider = {
        let conn = crate::orchestration_engine::open_state_rw()?;
        conn.query_row(
            "SELECT COALESCE(                (SELECT provider_name FROM projection_thread_sessions WHERE thread_id=?1),                json_extract((SELECT model_selection_json FROM projection_threads WHERE thread_id=?1), '$.provider'),                ''             )",
            params![thread_id],
            |r| r.get::<_, String>(0),
        )
        .unwrap_or_default()
    };
    let started = match provider.as_str() {
        "opencode" => crate::opencode_runner::prewarm_thread(thread_id)?,
        "pi" => crate::pi_runner::prewarm_thread(thread_id)?,
        "codex" => crate::codex_runner::prewarm_thread(thread_id)?,
        "claudeAgent" => crate::claude_runner::prewarm_thread(thread_id)?,
        "devin" | "omp" | "cursor" | "grok" | "droid" | "antigravity" | "acp" => {
            crate::acp_runner::prewarm_thread(&provider, thread_id)?
        }
        _ => false,
    };
    Ok(json!({"started": started}))
}

/// Upstream #2341: SYNARA_PROVIDER_SESSION_REAPER_MS — milliseconds a
/// provider session may sit inactive before the sweep stops it.
/// Unset or invalid values use the 3-minute default; zero or negative
/// disables the sweep entirely.
fn reaper_threshold_ms() -> Option<i64> {
    const DEFAULT: i64 = 180_000;
    match std::env::var("SYNARA_PROVIDER_SESSION_REAPER_MS") {
        Ok(raw) => match raw.trim().parse::<i64>() {
            Ok(n) if n <= 0 => None,
            Ok(n) => Some(n),
            Err(_) => Some(DEFAULT),
        },
        Err(_) => Some(DEFAULT),
    }
}

/// One sweep: stop every idle runtime session whose projection row has been
/// untouched past the threshold. Threads with an active turn anywhere are
/// skipped exactly like the on-demand stop command.
fn run_session_reaper_sweep() {
    let Some(threshold_ms) = reaper_threshold_ms() else {
        return;
    };
    let Ok(conn) = crate::orchestration_engine::open_state_rw() else {
        return;
    };
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let cutoff = crate::projects_fileops::iso8601(
        now_secs.saturating_sub((threshold_ms / 1000).max(0) as u64),
    );
    let mut stmt = match conn.prepare(
        "SELECT s.thread_id, s.provider_name FROM projection_thread_sessions s              JOIN projection_threads t ON t.thread_id = s.thread_id              WHERE s.status IN ('ready','running','connecting')                AND s.active_turn_id IS NULL                AND s.updated_at < ?1                AND t.parent_thread_id IS NULL                AND t.deleted_at IS NULL",
    ) {
        Ok(s) => s,
        Err(_) => return,
    };
    let rows: Vec<(String, String)> = stmt
        .query_map(rusqlite::params![cutoff], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        })
        .map(|q| q.filter_map(|r| r.ok()).collect())
        .unwrap_or_default();
    for (thread_id, provider) in rows {
        if crate::claude_runner::has_running_turn(&thread_id)
            || crate::acp_runner::has_running_turn(&thread_id)
            || crate::opencode_runner::has_running_turn(&thread_id)
            || crate::pi_runner::has_running_turn(&thread_id)
            || crate::codex_runner::has_running_turn(&thread_id)
        {
            continue;
        }
        match provider.as_str() {
            "opencode" => crate::opencode_runner::drop_thread_resources(&thread_id),
            "pi" => crate::pi_runner::drop_thread_resources(&thread_id),
            "codex" => crate::codex_runner::drop_thread_resources(&thread_id),
            "claudeAgent" => crate::claude_runner::drop_thread_resources(&thread_id),
            "devin" | "devinCloud" | "omp" | "cursor" | "grok" | "droid" | "antigravity" => {
                crate::acp_runner::drop_thread_resources(&thread_id)
            }
            _ => {}
        }
    }
}

/// Starts the one-minute reaper loop alongside the attachment cleanup worker.
pub fn start_session_reaper() {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            run_session_reaper_sweep();
        }
    });
}

fn stop_idle_runtime_session(payload: &Value) -> Result<Value, WsErr> {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .ok_or_else(|| err("threadId is required"))?;
    let conn = crate::orchestration_engine::open_state_rw()?;
    let (parent, status, active_turn, provider): (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT t.parent_thread_id, s.status, s.active_turn_id, s.provider_name              FROM projection_threads t              LEFT JOIN projection_thread_sessions s ON s.thread_id = t.thread_id              WHERE t.thread_id = ?1",
            params![thread_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .map_err(|_| err("Thread not found"))?;
    if parent.is_some() {
        return Err(err("Subagents share their parent thread's agent process."));
    }
    if active_turn.is_some()
        || crate::claude_runner::has_running_turn(thread_id)
        || crate::acp_runner::has_running_turn(thread_id)
        || crate::opencode_runner::has_running_turn(thread_id)
        || crate::pi_runner::has_running_turn(thread_id)
        || crate::codex_runner::has_running_turn(thread_id)
    {
        return Err(err(
            "Interrupt the current turn before stopping the agent process.",
        ));
    }
    if !matches!(status.as_deref(), Some("ready" | "running" | "connecting")) {
        return Ok(json!({"stopped": false}));
    }
    match provider.as_deref().unwrap_or("") {
        "opencode" => crate::opencode_runner::drop_thread_resources(thread_id),
        "pi" => crate::pi_runner::drop_thread_resources(thread_id),
        "codex" => crate::codex_runner::drop_thread_resources(thread_id),
        "claudeAgent" => crate::claude_runner::drop_thread_resources(thread_id),
        "devin" | "devinCloud" | "omp" | "cursor" | "grok" | "droid" | "antigravity" => {
            crate::acp_runner::drop_thread_resources(thread_id)
        }
        _ => {}
    }
    Ok(json!({"stopped": true}))
}

fn compact_thread(payload: &Value) -> Result<Value, WsErr> {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .ok_or_else(|| err("threadId is required"))?;
    let provider = {
        let conn = crate::orchestration_engine::open_state_rw()?;
        conn.query_row(
            "SELECT provider_name FROM projection_thread_sessions WHERE thread_id=?1",
            params![thread_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .unwrap_or_default()
    };
    let compacted = match provider.as_str() {
        "opencode" => crate::opencode_runner::compact_thread(thread_id)?,
        "pi" => crate::pi_runner::compact_thread(thread_id)?,
        "codex" => crate::codex_runner::compact_thread(thread_id)?,
        "claudeAgent" => crate::claude_runner::compact_thread(thread_id)?,
        "devin" | "grok" | "antigravity" => crate::acp_runner::compact_thread(thread_id)?,
        _ => false,
    };
    Ok(json!({"compacted": compacted}))
}

/// External MCP helpers mirroring `externalMcp/Layers/ExternalMcpService.ts`
/// and `launcher.ts`: hashed opaque secrets, the `mcp serve`/`mcp pair`
/// stdio configs, and the record → `ExternalMcpIntegration` view.
const EXTERNAL_MCP_AUDIENCE: &str = "synara.external-mcp";
const PAIRING_PREFIX: &str = "syn_pair_v1_";
const PAIRING_TTL_MS: i64 = 10 * 60 * 1_000;
const DEFAULT_EXPIRY_DAYS: i64 = 30;
const DEFAULT_RATE_LIMIT_PER_MINUTE: i64 = 60;
const DEFAULT_ACTIVE_TASK_LIMIT: i64 = 2;

fn mcp_home_dir() -> String {
    // `state_dir()` is `<home>/userdata`; the launcher's `--home-dir` is the
    // parent, matching ServerConfig.baseDir.
    state_dir().trim_end_matches("/userdata").to_string()
}

fn hash_external_mcp_secret(secret: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(EXTERNAL_MCP_AUDIENCE.as_bytes());
    h.update(b"\0");
    h.update(secret.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn base64url(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(T[(b0 >> 2) as usize] as char);
        out.push(T[(((b0 & 3) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(T[(((b1 & 15) << 2) | (b2 >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(T[(b2 & 63) as usize] as char);
        }
    }
    out
}

fn random_opaque(prefix: &str) -> String {
    format!("{prefix}{}", base64url(&crate::os_random::random_bytes(32)))
}

/// `externalMcpLauncher`: the native binary stands in for
/// `process.execPath` + the server entry script.
fn mcp_stdio(args: &[&str]) -> Value {
    let command = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "synara".to_string());
    let args: Vec<Value> = args.iter().map(|a| json!(a)).collect();
    json!({"command": command, "args": args})
}

fn mcp_serve_stdio(integration_id: &str) -> Value {
    mcp_stdio(&[
        "mcp",
        "serve",
        "--integration",
        integration_id,
        "--home-dir",
        &mcp_home_dir(),
    ])
}

fn mcp_pair_stdio(pairing_code: &str) -> Value {
    mcp_stdio(&[
        "mcp",
        "pair",
        "--code",
        pairing_code,
        "--home-dir",
        &mcp_home_dir(),
    ])
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn mcp_shell_command(config: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(c) = config.get("command").and_then(Value::as_str) {
        parts.push(shell_quote(c));
    }
    if let Some(args) = config.get("args").and_then(Value::as_array) {
        for a in args {
            if let Some(a) = a.as_str() {
                parts.push(shell_quote(a));
            }
        }
    }
    parts.join(" ")
}

fn load_active_projects(conn: &rusqlite::Connection) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT project_id, title FROM projection_projects \
         WHERE deleted_at IS NULL ORDER BY created_at ASC, project_id ASC",
    ) {
        if let Ok(rows) =
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        {
            out = rows.flatten().collect();
        }
    }
    out
}

struct McpIntegrationRow {
    integration_id: String,
    name: String,
    audience: String,
    client_kind: String,
    capabilities: Value,
    project_scope: String,
    created_at: String,
    expires_at: String,
    last_used_at: Option<String>,
    paired_at: Option<String>,
    revoked_at: Option<String>,
    rate_limit_per_minute: i64,
    concurrency_limit: Option<i64>,
}

fn read_integration_row(row: &rusqlite::Row) -> McpIntegrationRow {
    McpIntegrationRow {
        integration_id: row.get(0).unwrap_or_default(),
        name: row.get(1).unwrap_or_default(),
        audience: row.get(2).unwrap_or_default(),
        client_kind: row.get(3).unwrap_or_default(),
        capabilities: row
            .get::<_, String>(4)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(json!([])),
        project_scope: row.get(5).unwrap_or_else(|_| "selected".into()),
        created_at: row.get(6).unwrap_or_default(),
        expires_at: row.get(7).unwrap_or_default(),
        last_used_at: row.get(8).unwrap_or(None),
        paired_at: row.get(9).unwrap_or(None),
        revoked_at: row.get(10).unwrap_or(None),
        rate_limit_per_minute: row.get(11).unwrap_or(0),
        concurrency_limit: row.get::<_, Option<i64>>(12).ok().flatten(),
    }
}

const INTEGRATION_COLS: &str = "integration_id, name, audience, client_kind, \
     capabilities_json, project_scope, created_at, expires_at, last_used_at, \
     paired_at, revoked_at, rate_limit_per_minute, concurrency_limit";

/// `toView`: allowedProjects resolves to the live project list for
/// `project_scope = 'all'`, else the stored grant ids that still exist.
fn integration_view(
    conn: &rusqlite::Connection,
    rec: &McpIntegrationRow,
    projects: &[(String, String)],
) -> Value {
    let allowed: Vec<Value> = if rec.project_scope == "all" {
        projects
            .iter()
            .map(|(id, title)| json!({"projectId": id, "title": title}))
            .collect()
    } else {
        let mut out = Vec::new();
        if let Ok(mut ps) = conn.prepare(
            "SELECT p.project_id, COALESCE(pr.title, p.project_id) \
             FROM external_mcp_integration_projects p \
             LEFT JOIN projection_projects pr ON pr.project_id = p.project_id \
             WHERE p.integration_id = ?1 ORDER BY p.project_id",
        ) {
            if let Ok(mapped) = ps.query_map(params![rec.integration_id.clone()], |r| {
                Ok(json!({
                    "projectId": r.get::<_, String>(0)?,
                    "title": r.get::<_, String>(1)?,
                }))
            }) {
                out = mapped.flatten().collect();
            }
        }
        out
    };
    json!({
        "integrationId": rec.integration_id,
        "name": rec.name,
        "audience": rec.audience,
        "capabilities": rec.capabilities,
        "projectScope": rec.project_scope,
        "allowedProjects": allowed,
        "createdAt": rec.created_at,
        "expiresAt": rec.expires_at,
        "lastUsedAt": rec.last_used_at,
        "pairedAt": rec.paired_at,
        "revokedAt": rec.revoked_at,
        "rateLimitPerMinute": rec.rate_limit_per_minute,
        "concurrencyLimit": rec.concurrency_limit,
        "clientKind": rec.client_kind,
        "stdio": mcp_serve_stdio(&rec.integration_id),
    })
}

fn integration_by_id(
    conn: &rusqlite::Connection,
    integration_id: &str,
) -> Result<Option<McpIntegrationRow>, WsErr> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {INTEGRATION_COLS} FROM external_mcp_integrations \
             WHERE integration_id = ?1"
        ))
        .map_err(|e| err(e.to_string()))?;
    let mut rows = stmt
        .query(params![integration_id])
        .map_err(|e| err(e.to_string()))?;
    match rows.next().map_err(|e| err(e.to_string()))? {
        Some(row) => Ok(Some(read_integration_row(row))),
        None => Ok(None),
    }
}

/// `server.listExternalMcpIntegrations`: rows from external_mcp_integrations
/// with their project grants.
fn list_external_mcp_integrations() -> Result<Value, WsErr> {
    let Some(copy) = open_state_copy() else {
        return Err(err("state.sqlite is unavailable"));
    };
    let conn = &copy.conn;
    let projects = load_active_projects(conn);
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {INTEGRATION_COLS} FROM external_mcp_integrations ORDER BY created_at"
        ))
        .map_err(|e| err(e.to_string()))?;
    let mut rows = stmt.query([]).map_err(|e| err(e.to_string()))?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(|e| err(e.to_string()))? {
        let rec = read_integration_row(row);
        out.push(integration_view(conn, &rec, &projects));
    }
    Ok(Value::Array(out))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `makeSetup`: the create/refreshPairing success payload.
fn make_setup(
    conn: &rusqlite::Connection,
    rec: &McpIntegrationRow,
    pairing_code: &str,
    pairing_expires_at: &str,
) -> Result<Value, WsErr> {
    let projects = load_active_projects(conn);
    let pair = mcp_pair_stdio(pairing_code);
    Ok(json!({
        "integration": integration_view(conn, rec, &projects),
        "pairingCode": pairing_code,
        "pairingExpiresAt": pairing_expires_at,
        "setupCommand": mcp_shell_command(&pair),
        "stdio": pair,
    }))
}

/// `server.createExternalMcpIntegration`.
fn create_external_mcp_integration(payload: &Value) -> Result<Value, WsErr> {
    let project_scope = payload
        .get("projectScope")
        .and_then(Value::as_str)
        .unwrap_or("selected")
        .to_string();
    let mut project_ids: Vec<String> = Vec::new();
    if project_scope != "all" {
        for p in payload
            .get("projectIds")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            if let Some(id) = p.as_str() {
                if !project_ids.iter().any(|x| x == id) {
                    project_ids.push(id.to_string());
                }
            }
        }
    }
    let mut capabilities: Vec<String> = Vec::new();
    for c in payload
        .get("capabilities")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        if let Some(c) = c.as_str() {
            if !capabilities.iter().any(|x| x == c) {
                capabilities.push(c.to_string());
            }
        }
    }

    let conn = crate::orchestration_engine::open_state_rw()?;
    let active = load_active_projects(&conn);
    if project_scope == "selected" {
        if project_ids.is_empty() {
            return Err(err(
                "Select at least one project or grant access to all projects.",
            ));
        }
        if let Some(missing) = project_ids
            .iter()
            .find(|id| !active.iter().any(|(pid, _)| pid == *id))
        {
            return Err(err(format!("Project \"{missing}\" was not found.")));
        }
    }
    if capabilities.iter().any(|c| c == "tasks:create")
        && !capabilities.iter().any(|c| c == "projects:read")
    {
        return Err(err(
            "The \"tasks:create\" capability requires \"projects:read\".",
        ));
    }

    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let client_kind = payload
        .get("clientKind")
        .and_then(Value::as_str)
        .unwrap_or("other");
    let now = now_ms();
    let created_at = crate::todo::iso_from_ms(now);
    let expires_at = crate::todo::iso_from_ms(
        now + payload
            .get("expiresInDays")
            .and_then(Value::as_i64)
            .unwrap_or(DEFAULT_EXPIRY_DAYS)
            * 86_400_000,
    );
    let pairing_expires_at = crate::todo::iso_from_ms(now + PAIRING_TTL_MS);
    let integration_id = format!("mcp_int_{}", crate::orchestration_engine::uuid_v4());
    let pairing_code = random_opaque(PAIRING_PREFIX);
    let pairing_hash = hash_external_mcp_secret(&pairing_code);
    let caps_json = serde_json::to_string(&capabilities).unwrap_or_else(|_| "[]".into());
    // Per-pairing capacity is optional (upstream 133): an explicit null in the
    // payload means unlimited; a number must land in 1..=100; absent keeps the default.
    let concurrency_limit: Option<i64> = match payload.get("concurrencyLimit") {
        Some(Value::Null) => None,
        Some(v) => {
            let n = v.as_i64().unwrap_or(-1);
            if !(1..=100).contains(&n) {
                return Err(err("concurrencyLimit must be between 1 and 100."));
            }
            Some(n)
        }
        None => Some(DEFAULT_ACTIVE_TASK_LIMIT),
    };

    conn.execute_batch("BEGIN IMMEDIATE").map_err(|e| {
        err(format!(
            "Could not create the external MCP integration. {e}"
        ))
    })?;
    let result = (|| -> Result<(), WsErr> {
        conn.execute(
            "INSERT INTO external_mcp_integrations (
                integration_id, name, client_kind, audience, credential_hash,
                capabilities_json, project_scope, created_at, expires_at,
                last_used_at, paired_at, revoked_at,
                rate_limit_per_minute, concurrency_limit
            ) VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7, ?8, NULL, NULL, NULL, ?9, ?10)",
            params![
                integration_id,
                name,
                client_kind,
                EXTERNAL_MCP_AUDIENCE,
                caps_json,
                project_scope,
                created_at,
                expires_at,
                DEFAULT_RATE_LIMIT_PER_MINUTE,
                concurrency_limit,
            ],
        )
        .map_err(|e| {
            err(format!(
                "Could not create the external MCP integration. {e}"
            ))
        })?;
        for pid in &project_ids {
            conn.execute(
                "INSERT INTO external_mcp_integration_projects (integration_id, project_id) \
                 VALUES (?1, ?2)",
                params![integration_id, pid],
            )
            .map_err(|e| {
                err(format!(
                    "Could not create the external MCP integration. {e}"
                ))
            })?;
        }
        conn.execute(
            "INSERT INTO external_mcp_pairing_codes (
                pairing_hash, integration_id, created_at, expires_at, consumed_at
            ) VALUES (?1, ?2, ?3, ?4, NULL)",
            params![pairing_hash, integration_id, created_at, pairing_expires_at],
        )
        .map_err(|e| {
            err(format!(
                "Could not create the external MCP integration. {e}"
            ))
        })?;
        Ok(())
    })();
    match result {
        Ok(()) => {
            conn.execute_batch("COMMIT").ok();
        }
        Err(e) => {
            conn.execute_batch("ROLLBACK").ok();
            return Err(e);
        }
    }

    let Some(rec) = integration_by_id(&conn, &integration_id)? else {
        return Err(err("The new integration could not be read back."));
    };
    make_setup(&conn, &rec, &pairing_code, &pairing_expires_at)
}

/// `server.revokeExternalMcpIntegration` → `{ revoked: boolean }`.
fn revoke_external_mcp_integration(payload: &Value) -> Result<Value, WsErr> {
    let integration_id = payload
        .get("integrationId")
        .and_then(Value::as_str)
        .ok_or_else(|| err("missing integrationId"))?;
    let conn = crate::orchestration_engine::open_state_rw()?;
    let n = conn
        .execute(
            "UPDATE external_mcp_integrations \
             SET revoked_at = ?2, credential_hash = NULL \
             WHERE integration_id = ?1 AND revoked_at IS NULL",
            params![integration_id, crate::todo::iso_now_ms()],
        )
        .map_err(|e| {
            err(format!(
                "Could not revoke the external MCP integration. {e}"
            ))
        })?;
    Ok(json!({"revoked": n > 0}))
}

/// `server.updateExternalMcpIntegration` — upstream #1767: per-pairing
/// capacity (and the other owner-editable fields) can change after creation.
/// `concurrencyLimit` accepts a number in 1..=100 or null for unlimited;
/// absent keys leave the stored value untouched.
fn update_external_mcp_integration(payload: &Value) -> Result<Value, WsErr> {
    let integration_id = payload
        .get("integrationId")
        .and_then(Value::as_str)
        .ok_or_else(|| err("missing integrationId"))?;
    let conn = crate::orchestration_engine::open_state_rw()?;
    let Some(rec) = integration_by_id(&conn, integration_id)? else {
        return Err(err("The integration was not found."));
    };
    if rec.revoked_at.is_some() {
        return Err(err("A revoked integration cannot be edited."));
    }

    let mut name = rec.name.clone();
    if let Some(n) = payload.get("name").and_then(Value::as_str) {
        let trimmed = n.trim();
        if trimmed.is_empty() || trimmed.len() > 120 {
            return Err(err("name must be between 1 and 120 characters."));
        }
        name = trimmed.to_string();
    }

    let mut rate_limit = rec.rate_limit_per_minute;
    if let Some(v) = payload.get("rateLimitPerMinute") {
        let n = v.as_i64().unwrap_or(-1);
        if !(1..=10000).contains(&n) {
            return Err(err("rateLimitPerMinute must be between 1 and 10000."));
        }
        rate_limit = n;
    }

    let mut concurrency = rec.concurrency_limit;
    if let Some(v) = payload.get("concurrencyLimit") {
        if v.is_null() {
            concurrency = None;
        } else {
            let n = v.as_i64().unwrap_or(-1);
            if !(1..=100).contains(&n) {
                return Err(err("concurrencyLimit must be between 1 and 100."));
            }
            concurrency = Some(n);
        }
    }

    let mut capabilities: Vec<String> = rec
        .capabilities
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    if let Some(arr) = payload.get("capabilities").and_then(Value::as_array) {
        capabilities = Vec::new();
        for c in arr {
            if let Some(s) = c.as_str() {
                if !capabilities.iter().any(|x| x == s) {
                    capabilities.push(s.to_string());
                }
            }
        }
    }
    if capabilities.iter().any(|c| c == "tasks:create")
        && !capabilities.iter().any(|c| c == "projects:read")
    {
        return Err(err(
            "The \"tasks:create\" capability requires \"projects:read\".",
        ));
    }
    let caps_json = serde_json::to_string(&capabilities).unwrap_or_else(|_| "[]".into());

    // One transaction around the whole update: a project-scope validation
    // failure must not leave the integration with half-applied fields.
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| err(format!("Could not update the external MCP integration. {e}")))?;
    let applied = (|| -> Result<(), WsErr> {
        conn.execute(
            "UPDATE external_mcp_integrations \
             SET name = ?2, rate_limit_per_minute = ?3, concurrency_limit = ?4, capabilities_json = ?5 \
             WHERE integration_id = ?1",
            params![integration_id, name, rate_limit, concurrency, caps_json],
        )
        .map_err(|e| err(format!("Could not update the external MCP integration. {e}")))?;

    if payload.get("projectScope").is_some() || payload.get("projectIds").is_some() {
        let active = load_active_projects(&conn);
        let scope = payload
            .get("projectScope")
            .and_then(Value::as_str)
            .unwrap_or(&rec.project_scope)
            .to_string();
        conn.execute(
            "UPDATE external_mcp_integrations SET project_scope = ?2 WHERE integration_id = ?1",
            params![integration_id, scope],
        )
        .map_err(|e| err(format!("Could not update the external MCP integration. {e}")))?;
        conn.execute(
            "DELETE FROM external_mcp_integration_projects WHERE integration_id = ?1",
            params![integration_id],
        )
        .map_err(|e| err(format!("Could not update the external MCP integration. {e}")))?;
        if scope != "all" {
            let mut ids: Vec<String> = Vec::new();
            for p in payload
                .get("projectIds")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                if let Some(id) = p.as_str() {
                    if !ids.iter().any(|x| x == id) {
                        ids.push(id.to_string());
                    }
                }
            }
            if ids.is_empty() {
                return Err(err(
                    "Select at least one project or grant access to all projects.",
                ));
            }
            if let Some(missing) = ids.iter().find(|id| !active.iter().any(|(pid, _)| pid == *id))
            {
                return Err(err(format!("Project \"{missing}\" was not found.")));
            }
            for pid in &ids {
                conn.execute(
                    "INSERT INTO external_mcp_integration_projects (integration_id, project_id) \
                     VALUES (?1, ?2)",
                    params![integration_id, pid],
                )
                .map_err(|e| {
                    err(format!("Could not update the external MCP integration. {e}"))
                })?;
            }
        }
    }
        Ok(())
    })();
    match applied {
        Ok(()) => {
            conn.execute_batch("COMMIT").ok();
        }
        Err(e) => {
            conn.execute_batch("ROLLBACK").ok();
            return Err(e);
        }
    }

    let Some(updated) = integration_by_id(&conn, integration_id)? else {
        return Err(err("The integration was not found."));
    };
    let projects = load_active_projects(&conn);
    Ok(json!({"integration": integration_view(&conn, &updated, &projects)}))
}

/// `server.refreshExternalMcpPairing`.
fn refresh_external_mcp_pairing(payload: &Value) -> Result<Value, WsErr> {
    let integration_id = payload
        .get("integrationId")
        .and_then(Value::as_str)
        .ok_or_else(|| err("missing integrationId"))?;
    let conn = crate::orchestration_engine::open_state_rw()?;
    let Some(rec) = integration_by_id(&conn, integration_id)? else {
        return Err(err(
            "Only an active, not-yet-paired integration can receive a new pairing code.",
        ));
    };
    let now = now_ms();
    let now_iso = crate::todo::iso_from_ms(now);
    if rec.revoked_at.is_some() || rec.expires_at <= now_iso {
        return Err(err(
            "Only an active, not-yet-paired integration can receive a new pairing code.",
        ));
    }
    let has_credential: bool = conn
        .query_row(
            "SELECT credential_hash IS NOT NULL FROM external_mcp_integrations \
             WHERE integration_id = ?1",
            params![integration_id],
            |r| r.get(0),
        )
        .unwrap_or(true);
    if has_credential {
        return Err(err(
            "Only an active, not-yet-paired integration can receive a new pairing code.",
        ));
    }
    let pairing_code = random_opaque(PAIRING_PREFIX);
    let pairing_hash = hash_external_mcp_secret(&pairing_code);
    let pairing_expires_at = crate::todo::iso_from_ms(now + PAIRING_TTL_MS);

    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| err(format!("Could not refresh pairing. {e}")))?;
    let refreshed = (|| -> Result<bool, WsErr> {
        let active: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM external_mcp_integrations \
                 WHERE integration_id = ?1 AND credential_hash IS NULL \
                   AND paired_at IS NULL AND revoked_at IS NULL AND expires_at > ?2",
                params![integration_id, now_iso],
                |r| r.get(0),
            )
            .map_err(|e| err(format!("Could not refresh pairing. {e}")))?;
        if active == 0 {
            return Ok(false);
        }
        conn.execute(
            "DELETE FROM external_mcp_pairing_codes WHERE integration_id = ?1",
            params![integration_id],
        )
        .map_err(|e| err(format!("Could not refresh pairing. {e}")))?;
        conn.execute(
            "INSERT INTO external_mcp_pairing_codes (
                pairing_hash, integration_id, created_at, expires_at, consumed_at
            ) VALUES (?1, ?2, ?3, ?4, NULL)",
            params![pairing_hash, integration_id, now_iso, pairing_expires_at],
        )
        .map_err(|e| err(format!("Could not refresh pairing. {e}")))?;
        Ok(true)
    })();
    match refreshed {
        Ok(true) => {
            conn.execute_batch("COMMIT").ok();
        }
        Ok(false) => {
            conn.execute_batch("ROLLBACK").ok();
            return Err(err(
                "The integration was paired, revoked, or expired before pairing could be refreshed.",
            ));
        }
        Err(e) => {
            conn.execute_batch("ROLLBACK").ok();
            return Err(e);
        }
    }
    make_setup(&conn, &rec, &pairing_code, &pairing_expires_at)
}


fn command_output_with_timeout(
    binary: &str,
    args: &[&str],
    timeout: std::time::Duration,
) -> Option<std::process::Output> {
    let unique = format!(
        "synara-devin-probe-{}-{}",
        std::process::id(),
        now_ms_i64()
    );
    let stdout_path = std::env::temp_dir().join(format!("{unique}.out"));
    let stderr_path = std::env::temp_dir().join(format!("{unique}.err"));
    let stdout = std::fs::File::create(&stdout_path).ok()?;
    let stderr = std::fs::File::create(&stderr_path).ok()?;
    let mut child = crate::acp_runner::provider_process_command(binary)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .ok()?;
    let started = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Err(_) => break None,
        }
    }?;
    let stdout_bytes = std::fs::read(&stdout_path).unwrap_or_default();
    let stderr_bytes = std::fs::read(&stderr_path).unwrap_or_default();
    let _ = std::fs::remove_file(stdout_path);
    let _ = std::fs::remove_file(stderr_path);
    Some(std::process::Output {
        status,
        stdout: stdout_bytes,
        stderr: stderr_bytes,
    })
}

fn doctor_check_text(check: &Value) -> Option<String> {
    let label = check.get("check").and_then(Value::as_str)?.trim();
    let detail = check
        .get("detail")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let code = check
        .get("code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if label.is_empty() {
        return None;
    }
    let label = code.map_or_else(|| label.to_string(), |code| format!("{label} ({code})"));
    Some(match detail {
        Some(detail) => format!("{label}: {}", detail.chars().take(160).collect::<String>()),
        None => label,
    })
}

fn doctor_check_list(checks: &[&Value]) -> String {
    let rendered: Vec<String> = checks.iter().take(3).filter_map(|v| doctor_check_text(v)).collect();
    let remainder = checks.len().saturating_sub(3);
    if remainder > 0 {
        format!("{}; and {remainder} more", rendered.join("; "))
    } else {
        rendered.join("; ")
    }
}

/// Best-effort interpretation of `devin doctor --json`: failures degrade the
/// provider, warnings become a ready-state notice, malformed/unavailable
/// output carries no health signal.
fn devin_doctor_impact(stdout: &[u8]) -> Option<(&'static str, String)> {
    if stdout.len() > 1024 * 1024 {
        return None;
    }
    let report: Value = serde_json::from_slice(stdout).ok()?;
    let ok = report.get("ok").and_then(Value::as_bool)?;
    let checks = report.get("checks").and_then(Value::as_array)?;
    let mut failing = Vec::new();
    let mut warning = Vec::new();
    for check in checks {
        let status = check
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if status == "fail" {
            failing.push(check);
        } else if status != "pass" && status != "skip" {
            warning.push(check);
        }
    }
    if !failing.is_empty() {
        let subject = if failing.len() == 1 {
            "a failing environment check".to_string()
        } else {
            format!("{} failing environment checks", failing.len())
        };
        return Some((
            "degraded",
            format!(
                "Devin doctor reports {subject}: {}.",
                doctor_check_list(&failing)
            ),
        ));
    }
    if !warning.is_empty() {
        let subject = if warning.len() == 1 {
            "a warning".to_string()
        } else {
            format!("{} warnings", warning.len())
        };
        return Some((
            "notice",
            format!(
                "Devin doctor reports {subject}: {}.",
                doctor_check_list(&warning)
            ),
        ));
    }
    if !ok {
        return Some((
            "degraded",
            "Devin doctor reports the environment is unhealthy without naming a failing check. Run `devin doctor` for the full report.".to_string(),
        ));
    }
    Some(("none", String::new()))
}

fn probe_devin_doctor(binary: &str) -> Option<(&'static str, String)> {
    let output = command_output_with_timeout(
        binary,
        &["doctor", "--json", "--process-model", "in-process"],
        std::time::Duration::from_secs(10),
    )?;
    devin_doctor_impact(&output.stdout)
}

fn devin_version(binary: &str) -> Option<String> {
    let output = command_output_with_timeout(binary, &["--version"], std::time::Duration::from_secs(5))?;
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    text.split_whitespace()
        .find(|part| part.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .map(str::to_string)
}

fn devin_status_snapshot(provider: &str, binary: &str, enabled: bool) -> Value {
    let installed = binary_on_path(binary);
    let mut message_parts = Vec::new();
    let mut status = if installed { "ready" } else { "error" };
    let mut auth_status = "unknown";
    let has_key = crate::acp_runner::devin_has_headless_credentials();
    if installed {
        if let Some((kind, message)) = probe_devin_doctor(binary) {
            if kind == "degraded" {
                status = "warning";
                message_parts.push(message);
            } else if kind == "notice" {
                message_parts.push(message);
            }
        }
        if has_key {
            auth_status = "authenticated";
        } else {
            message_parts.push(
                "Devin CLI is installed. Run `devin auth login` to authenticate locally, or set WINDSURF_API_KEY before starting a session.".to_string(),
            );
        }
    } else {
        message_parts.push(format!(
            "Devin CLI (`{binary}`) is not installed or not on PATH."
        ));
    }
    let mut snapshot = json!({
        "provider": provider,
        "instanceId": provider,
        "driver": provider,
        "displayName": if provider == "devinCloud" { "Devin Cloud" } else { "Devin" },
        "enabled": enabled,
        "installed": installed,
        "status": status,
        "available": installed && enabled,
        "authStatus": auth_status,
        "checkedAt": iso_now(),
    });
    if installed && has_key {
        snapshot["authType"] = json!("apiKey");
        snapshot["authLabel"] = json!("Devin API Key");
    }
    if let Some(version) = installed.then(|| devin_version(binary)).flatten() {
        snapshot["version"] = json!(version);
    }
    if !message_parts.is_empty() {
        snapshot["message"] = json!(message_parts.join(" "));
    }
    snapshot
}

fn refresh_devin_statuses(
    dir: &std::path::Path,
    settings: Option<&Value>,
) -> Result<(), WsErr> {
    std::fs::create_dir_all(dir).map_err(|e| err(format!("provider-status dir: {e}")))?;
    for provider in ["devin", "devinCloud"] {
        let binary = settings
            .and_then(|value| value.pointer(&format!("/providers/{provider}/binaryPath")))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("devin");
        let enabled = settings
            .and_then(|value| value.pointer(&format!("/providers/{provider}/enabled")))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let snapshot = devin_status_snapshot(provider, binary, enabled);
        if let Ok(text) = serde_json::to_string_pretty(&snapshot) {
            std::fs::write(dir.join(format!("{provider}.json")), text)
                .map_err(|e| err(format!("write {provider} provider status: {e}")))?;
        }
    }
    Ok(())
}

/// `server.refreshProviders`: re-probe each provider's configured binary and
/// rewrite its provider-status snapshot in place, preserving fields only a
/// live probe can know (auth, version advisory).

/// upstream providerMaintenance.ts: npm package backing each CLI provider.
fn npm_package_for(provider: &str) -> Option<&'static str> {
    match provider {
        "codex" => Some("@openai/codex"),
        "claude" | "claudeAgent" => Some("@anthropic-ai/claude-code"),
        "droid" => Some("@factory/cli"),
        "opencode" => Some("opencode-ai"),
        "pi" => Some("@earendil-works/pi-coding-agent"),
        _ => None,
    }
}

/// upstream nativeUpdate: CLIs that self-update rather than via npm.
fn native_update_command(provider: &str, binary: &str) -> Option<String> {
    let args = match provider {
        "claude" | "claudeAgent" | "antigravity" | "droid" | "pi" => "update",
        "opencode" => "upgrade",
        _ => return None,
    };
    let executable = if binary.chars().any(char::is_whitespace) {
        format!("\"{binary}\"")
    } else {
        binary.to_string()
    };
    Some(format!("{executable} {args}"))
}

fn shell_command(command: &str) -> std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("cmd.exe");
        cmd.args(["/C", command]);
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", command]);
        cmd
    }
}

fn shell_escape(s: &str) -> String {
    #[cfg(windows)]
    {
        format!("\"{}\"", s.replace('"', "\\\""))
    }
    #[cfg(not(windows))]
    {
        let escaped_quote = format!("'{}''", char::from(92));
        format!("'{}'", s.replace('\'', &escaped_quote))
    }
}

#[cfg(windows)]
fn resolve_windows_binary_path(binary: &str) -> Option<String> {
    crate::process_command::resolve_executable_on_path(binary)
        .map(|path| path.to_string_lossy().into_owned())
}

fn detail_from_command_result(result: &CliCommandResult) -> Option<String> {
    let stderr = result.stderr.trim();
    if !stderr.is_empty() {
        return Some(stderr.to_string());
    }
    let stdout = result.stdout.trim();
    if !stdout.is_empty() {
        return Some(stdout.to_string());
    }
    if result.code != 0 {
        return Some(format!("Command exited with code {}.", result.code));
    }
    None
}

fn extract_auth_boolean(value: &Value) -> Option<bool> {
    if let Some(entries) = value.as_array() {
        return entries.iter().find_map(extract_auth_boolean);
    }
    let object = value.as_object()?;
    for key in ["authenticated", "isAuthenticated", "loggedIn", "isLoggedIn"] {
        if let Some(auth) = object.get(key).and_then(Value::as_bool) {
            return Some(auth);
        }
    }
    for key in ["auth", "status", "session", "account"] {
        if let Some(auth) = object.get(key).and_then(extract_auth_boolean) {
            return Some(auth);
        }
    }
    None
}

fn claude_auth_output_lower(result: &CliCommandResult) -> String {
    format!("{}\n{}", result.stdout, result.stderr).to_lowercase()
}

fn read_claude_auth_json_marker(result: &CliCommandResult) -> (bool, Option<bool>) {
    let trimmed = result.stdout.trim();
    if trimmed.is_empty() || (!trimmed.starts_with('{') && !trimmed.starts_with('[')) {
        return (false, None);
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(value) => (true, extract_auth_boolean(&value)),
        Err(_) => (true, None),
    }
}

#[derive(Clone, Debug, PartialEq)]
struct ParsedClaudeAuthStatus {
    status: &'static str,
    auth_status: &'static str,
    message: Option<String>,
}

fn parse_claude_auth_status_output(result: &CliCommandResult) -> ParsedClaudeAuthStatus {
    let lower = claude_auth_output_lower(result);
    if lower.contains("unknown command")
        || lower.contains("unrecognized command")
        || lower.contains("unexpected argument")
    {
        return ParsedClaudeAuthStatus {
            status: "warning",
            auth_status: "unknown",
            message: Some(
                "Claude Agent authentication status command is unavailable in this version of Claude."
                    .to_string(),
            ),
        };
    }
    if lower.contains("not logged in")
        || lower.contains("login required")
        || lower.contains("authentication required")
        || lower.contains("run `claude login`")
        || lower.contains("run claude login")
    {
        return ParsedClaudeAuthStatus {
            status: "error",
            auth_status: "unauthenticated",
            message: Some("Claude is not authenticated. Run `claude auth login` and try again.".to_string()),
        };
    }

    let (attempted_json, auth) = read_claude_auth_json_marker(result);
    if auth == Some(true) {
        return ParsedClaudeAuthStatus {
            status: "ready",
            auth_status: "authenticated",
            message: None,
        };
    }
    if auth == Some(false) {
        return ParsedClaudeAuthStatus {
            status: "error",
            auth_status: "unauthenticated",
            message: Some("Claude is not authenticated. Run `claude auth login` and try again.".to_string()),
        };
    }
    if attempted_json {
        return ParsedClaudeAuthStatus {
            status: "warning",
            auth_status: "unknown",
            message: Some(
                "Could not verify Claude authentication status from JSON output (missing auth marker)."
                    .to_string(),
            ),
        };
    }
    if result.code == 0 {
        return ParsedClaudeAuthStatus {
            status: "ready",
            auth_status: "authenticated",
            message: None,
        };
    }
    let detail = detail_from_command_result(result);
    ParsedClaudeAuthStatus {
        status: "warning",
        auth_status: "unknown",
        message: Some(match detail {
            Some(detail) => format!("Could not verify Claude authentication status. {detail}"),
            None => "Could not verify Claude authentication status.".to_string(),
        }),
    }
}

fn find_string_deep_impl(
    value: &Value,
    direct_keys: &[&str],
    container_keys: &[&str],
    trim_values: bool,
) -> Option<String> {
    if let Some(entries) = value.as_array() {
        return entries
            .iter()
            .find_map(|entry| find_string_deep_impl(entry, direct_keys, container_keys, trim_values));
    }
    let object = value.as_object()?;
    for key in direct_keys {
        if let Some(found) = object.get(*key).and_then(Value::as_str) {
            let found = if trim_values { found.trim() } else { found };
            if !found.is_empty() {
                return Some(found.to_string());
            }
        }
    }
    for key in container_keys {
        if let Some(found) = object
            .get(*key)
            .and_then(|nested| find_string_deep_impl(nested, direct_keys, container_keys, trim_values))
        {
            return Some(found);
        }
    }
    None
}

fn find_string_deep(value: &Value, direct_keys: &[&str], container_keys: &[&str]) -> Option<String> {
    find_string_deep_impl(value, direct_keys, container_keys, false)
}

fn find_trimmed_string_deep(
    value: &Value,
    direct_keys: &[&str],
    container_keys: &[&str],
) -> Option<String> {
    find_string_deep_impl(value, direct_keys, container_keys, true)
}

fn extract_subscription_type_from_output(result: &CliCommandResult) -> Option<String> {
    let value = serde_json::from_str::<Value>(result.stdout.trim()).ok()?;
    find_string_deep(
        &value,
        &[
            "subscriptionType",
            "subscription_type",
            "plan",
            "tier",
            "planType",
            "plan_type",
        ],
        &["account", "subscription", "user", "billing"],
    )
}

fn extract_claude_auth_method_from_output(result: &CliCommandResult) -> Option<String> {
    let value = serde_json::from_str::<Value>(result.stdout.trim()).ok()?;
    find_string_deep(
        &value,
        &["authMethod", "auth_method"],
        &["auth", "account", "session"],
    )
}

fn to_title_case_words(value: &str) -> String {
    value
        .split(|ch: char| ch.is_whitespace() || ch == '_' || ch == '-')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn claude_subscription_label(subscription_type: &str) -> String {
    let normalized = subscription_type
        .to_lowercase()
        .chars()
        .filter(|ch| !matches!(ch, ' ' | '_' | '-'))
        .collect::<String>();
    match normalized.as_str() {
        "max" | "maxplan" | "max5" | "max20" => "Max".to_string(),
        "enterprise" => "Enterprise".to_string(),
        "team" => "Team".to_string(),
        "pro" => "Pro".to_string(),
        "free" => "Free".to_string(),
        _ => to_title_case_words(subscription_type),
    }
}

fn claude_auth_metadata(
    subscription_type: Option<&str>,
    auth_method: Option<&str>,
) -> Option<(String, String)> {
    let normalized_method = auth_method
        .map(|method| method.to_lowercase()
            .chars()
            .filter(|ch| !matches!(ch, ' ' | '_' | '-'))
            .collect::<String>());
    if normalized_method.as_deref() == Some("apikey") {
        return Some(("apiKey".to_string(), "Claude API Key".to_string()));
    }
    subscription_type.map(|subscription| {
        (
            subscription.to_string(),
            format!("Claude {} Subscription", claude_subscription_label(subscription)),
        )
    })
}

fn parse_claude_account_identity_from_output(result: &CliCommandResult) -> (Option<String>, Option<String>) {
    let trimmed = result.stdout.trim();
    if result.code != 0 || !trimmed.starts_with('{') {
        return (None, None);
    }
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        return (None, None);
    };
    if extract_auth_boolean(&value) != Some(true)
        || value
            .get("authMethod")
            .and_then(Value::as_str)
            .map(|method| method.to_lowercase())
            .as_deref()
            != Some("claude.ai")
    {
        return (None, None);
    }
    (
        value
            .get("email")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        value
            .get("orgName")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
    )
}

fn is_structured_claude_auth_false_negative_candidate(
    result: &CliCommandResult,
    parsed: &ParsedClaudeAuthStatus,
) -> bool {
    let lower = claude_auth_output_lower(result);
    parsed.auth_status == "unauthenticated"
        && result.code == 0
        && read_claude_auth_json_marker(result).1 == Some(false)
        && !lower.contains("not logged in")
        && !lower.contains("login required")
        && !lower.contains("authentication required")
        && !lower.contains("run `claude login`")
        && !lower.contains("run claude login")
}

#[derive(Clone, Debug, Default, PartialEq)]
struct ClaudeCredentialsSummary {
    usable: bool,
    subscription_type: Option<String>,
}

fn command_environment_value(command: &std::process::Command, key: &str) -> Option<String> {
    let entries = command
        .get_envs()
        .map(|(name, value)| {
            (
                name.to_string_lossy().into_owned(),
                value.map(|value| value.to_string_lossy().into_owned()),
            )
        })
        .collect::<Vec<_>>();
    for (name, value) in entries.iter().rev() {
        let matches = if cfg!(windows) {
            name.eq_ignore_ascii_case(key)
        } else {
            name == key
        };
        if matches {
            return value.clone();
        }
    }
    std::env::var(key).ok().filter(|value| !value.trim().is_empty())
}

fn read_claude_cli_credentials_content(content: &str, now_ms: i64) -> ClaudeCredentialsSummary {
    let Ok(root) = serde_json::from_str::<Value>(content) else {
        return ClaudeCredentialsSummary::default();
    };
    let Some(oauth) = root.get("claudeAiOauth").and_then(Value::as_object) else {
        return ClaudeCredentialsSummary::default();
    };
    let non_empty = |key: &str| {
        oauth
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let access_token = non_empty("accessToken");
    let refresh_token = non_empty("refreshToken");
    if access_token.is_none() && refresh_token.is_none() {
        return ClaudeCredentialsSummary::default();
    }
    let expires_at = oauth.get("expiresAt").and_then(Value::as_f64).map(|v| v as i64);
    let usable = expires_at.is_none_or(|expires_at| expires_at > now_ms || refresh_token.is_some());
    ClaudeCredentialsSummary {
        usable,
        subscription_type: non_empty("subscriptionType"),
    }
}

fn read_claude_cli_credentials_summary(
    command: &std::process::Command,
) -> ClaudeCredentialsSummary {
    let home = command_environment_value(command, "HOME")
        .or_else(|| command_environment_value(command, "USERPROFILE"))
        .unwrap_or_else(crate::claude_runner::user_home_dir);
    let mut paths = Vec::new();
    if let Some(config_dir) = command_environment_value(command, "CLAUDE_CONFIG_DIR") {
        paths.push(
            std::path::Path::new(&config_dir)
                .join(".credentials.json")
                .to_string_lossy()
                .into_owned(),
        );
    }
    paths.push(
        std::path::Path::new(&home)
            .join(".claude")
            .join(".credentials.json")
            .to_string_lossy()
            .into_owned(),
    );
    paths.dedup();
    for path in paths {
        let Ok(content) = std::fs::read_to_string(path) else {
            continue;
        };
        let summary = read_claude_cli_credentials_content(&content, now_ms_i64());
        if summary.usable {
            return summary;
        }
    }
    ClaudeCredentialsSummary::default()
}

fn claude_subscription_cache() -> &'static std::sync::Mutex<
    std::collections::HashMap<String, (i64, Option<String>)>,
> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, (i64, Option<String>)>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn claude_subscription_environment_key(environment: &[(String, String)]) -> Value {
    if environment.is_empty() {
        return Value::Null;
    }
    let mut pairs = environment.to_vec();
    pairs.sort_by(|left, right| left.0.cmp(&right.0));
    let mut object = serde_json::Map::new();
    for (name, value) in pairs {
        object.insert(name, json!(hash_cache_component(&value)));
    }
    Value::Object(object)
}

fn claude_subscription_probe_key(
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
) -> String {
    json!({
        "instanceId": instance.instance_id.trim(),
        "binaryPath": binary.trim(),
        "homeDir": crate::claude_runner::user_home_dir(),
        "homePath": instance
            .config
            .get("homePath")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty()),
        "isolationRootDir": state_dir(),
        "environment": claude_subscription_environment_key(
            &crate::provider_instances::instance_start_environment(instance),
        ),
    })
    .to_string()
}

fn probe_claude_subscription_process(
    binary: &str,
    instance_id: &str,
) -> Option<String> {
    let mut command = crate::claude_runner::claude_subscription_probe_command(binary, Some(instance_id));
    let mut child = command.spawn().ok()?;
    let pid = child.id();
    let mut stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let subscription = (|| {
            use std::io::{BufRead, Write};
            let frame = json!({
                "request_id": "synara-subscription-probe",
                "type": "control_request",
                "request": {"subtype": "initialize"},
            });
            writeln!(stdin, "{frame}").ok()?;
            stdin.flush().ok()?;
            let mut reader = std::io::BufReader::new(stdout);
            loop {
                let mut line = String::new();
                let count = reader.read_line(&mut line).ok()?;
                if count == 0 {
                    return None;
                }
                let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                if value.get("type").and_then(Value::as_str) != Some("control_response")
                    || value.pointer("/response/request_id").and_then(Value::as_str)
                        != Some("synara-subscription-probe")
                {
                    continue;
                }
                if value.pointer("/response/subtype").and_then(Value::as_str) != Some("success") {
                    return None;
                }
                return value
                    .pointer("/response/response/account/subscriptionType")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string);
            }
        })();
        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        let _ = tx.send(subscription);
    });
    match rx.recv_timeout(std::time::Duration::from_secs(8)) {
        Ok(value) => value,
        Err(_) => {
            terminate_process_id(pid);
            let _ = rx.recv_timeout(std::time::Duration::from_secs(2));
            None
        }
    }
}

fn resolve_claude_subscription_type(
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
) -> Option<String> {
    let key = claude_subscription_probe_key(binary, instance);
    let now = now_ms_i64();
    if let Ok(cache) = claude_subscription_cache().lock() {
        if let Some((expires_at, value)) = cache.get(&key) {
            if *expires_at > now {
                return value.clone();
            }
        }
    }
    let value = probe_claude_subscription_process(binary, &instance.instance_id);
    if let Ok(mut cache) = claude_subscription_cache().lock() {
        cache.insert(key, (now + 5 * 60_000, value.clone()));
    }
    value
}

struct ClaudeAuthProbeResult {
    parsed: ParsedClaudeAuthStatus,
    auth_type: Option<String>,
    auth_label: Option<String>,
    account_email: Option<String>,
    account_organization: Option<String>,
}

fn claude_auth_status_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

/// Serialize an expired-login refresh with every other `claude auth status`
/// probe. `auth status` can redeem a single-use refresh token, so concurrent
/// invocations must not race. Bounded by the caller's deadline and cancellable
/// while waiting for the lock.
pub(crate) fn acquire_claude_auth_status_lock_until(
    deadline: std::time::Instant,
    cancelled: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Option<std::sync::MutexGuard<'static, ()>> {
    let lock = claude_auth_status_lock();
    loop {
        if cancelled.load(std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        match lock.try_lock() {
            Ok(guard) => return Some(guard),
            Err(std::sync::TryLockError::Poisoned(error)) => return Some(error.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
}

fn run_claude_auth_status_probe(
    binary: &str,
    instance_id: &str,
) -> Result<Option<CliCommandResult>, String> {
    // `auth status` can redeem a rotating OAuth refresh token. Keep every
    // invocation serialized, but release the lock before the false-negative
    // retry delay so another probe is not blocked while this one sleeps.
    let _guard = claude_auth_status_lock()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let command = crate::claude_runner::claude_auth_status_command(binary, Some(instance_id));
    run_command_with_timeout(command, std::time::Duration::from_secs(20))
}

fn probe_claude_auth_status(
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
) -> ClaudeAuthProbeResult {
    let output = match run_claude_auth_status_probe(binary, &instance.instance_id) {
        Ok(Some(output)) => output,
        Ok(None) => {
            return ClaudeAuthProbeResult {
                parsed: ParsedClaudeAuthStatus {
                    status: "warning",
                    auth_status: "unknown",
                    message: Some(
                        "Could not verify Claude authentication status. Timed out while running command."
                            .to_string(),
                    ),
                },
                auth_type: None,
                auth_label: None,
                account_email: None,
                account_organization: None,
            };
        }
        Err(error) => {
            return ClaudeAuthProbeResult {
                parsed: ParsedClaudeAuthStatus {
                    status: "warning",
                    auth_status: "unknown",
                    message: Some(format!(
                        "Could not verify Claude authentication status: {error}."
                    )),
                },
                auth_type: None,
                auth_label: None,
                account_email: None,
                account_organization: None,
            };
        }
    };

    let mut output = output;
    let mut parsed = parse_claude_auth_status_output(&output);
    let credential_command =
        crate::claude_runner::claude_auth_status_command(binary, Some(&instance.instance_id));
    let credential_summary = read_claude_cli_credentials_summary(&credential_command);
    if !credential_summary.usable
        && is_structured_claude_auth_false_negative_candidate(&output, &parsed)
    {
        std::thread::sleep(std::time::Duration::from_secs(1));
        if let Ok(Some(retry_output)) = run_claude_auth_status_probe(binary, &instance.instance_id) {
            output = retry_output;
            parsed = parse_claude_auth_status_output(&output);
        }
    }

    let structured_false_negative =
        is_structured_claude_auth_false_negative_candidate(&output, &parsed);
    let credential_probe_subscription_type = if credential_summary.usable && structured_false_negative {
        resolve_claude_subscription_type(binary, instance)
    } else {
        None
    };
    let rescued = credential_probe_subscription_type.is_some();
    let effective_parsed = if rescued {
        ParsedClaudeAuthStatus {
            status: "ready",
            auth_status: "authenticated",
            message: None,
        }
    } else {
        parsed
    };

    let mut subscription_type = extract_subscription_type_from_output(&output)
        .or(credential_probe_subscription_type)
        .or(if rescued {
            credential_summary.subscription_type.clone()
        } else {
            None
        });
    let auth_method = extract_claude_auth_method_from_output(&output).or(if rescued {
        Some("claude.ai".to_string())
    } else {
        None
    });
    if subscription_type.is_none() && effective_parsed.auth_status == "authenticated" {
        subscription_type = resolve_claude_subscription_type(binary, instance);
    }
    let (auth_type, auth_label) = claude_auth_metadata(
        subscription_type.as_deref(),
        auth_method.as_deref(),
    )
    .map(|(auth_type, auth_label)| (Some(auth_type), Some(auth_label)))
    .unwrap_or((None, None));
    let (account_email, account_organization) = if effective_parsed.auth_status == "authenticated" {
        parse_claude_account_identity_from_output(&output)
    } else {
        (None, None)
    };
    ClaudeAuthProbeResult {
        parsed: effective_parsed,
        auth_type,
        auth_label,
        account_email,
        account_organization,
    }
}


#[derive(Debug)]
enum CliVersionProbeOutcome {
    Missing,
    Failure(String),
    Timeout,
    Nonzero(CliCommandResult),
    Success(CliCommandResult),
}

#[cfg(windows)]
fn invalid_windows_pe_image(path: &std::path::Path) -> bool {
    // `CreateProcess` can remain stuck in the Windows compatibility path for
    // a malformed image. Reject obviously invalid PE files before spawning:
    // upstream still surfaces this as a health-check execution failure, but
    // the probe cannot poison later process creation in the backend.
    if path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_none_or(|extension| !extension.eq_ignore_ascii_case("exe"))
    {
        return false;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return true;
    };
    if bytes.len() < 0x40 || bytes.get(0..2) != Some(b"MZ") {
        return true;
    }
    let pe_offset = u32::from_le_bytes([
        bytes[0x3c],
        bytes[0x3d],
        bytes[0x3e],
        bytes[0x3f],
    ]) as usize;
    pe_offset
        .checked_add(4)
        .is_none_or(|end| end > bytes.len() || bytes[pe_offset..end] != *b"PE\0\0")
}

fn is_missing_command_spawn_error(error: &str) -> bool {
    let lower = error.to_lowercase();
    lower.contains("enoent")
        || lower.contains("notfound")
        || lower.contains("program not found")
        || lower.contains("command not found")
        || lower.contains("cannot find the file")
        || lower.contains("(os error 2)")
}

fn classify_version_command(
    command: std::process::Command,
    timeout: std::time::Duration,
) -> CliVersionProbeOutcome {
    match run_command_with_timeout(command, timeout) {
        Ok(Some(result)) if result.code == 0 => CliVersionProbeOutcome::Success(result),
        Ok(Some(result)) if cfg!(windows) && (result.code == 9009
            || result.stderr.to_lowercase().contains("is not recognized as an internal or external command")) => {
            CliVersionProbeOutcome::Missing
        }
        Ok(Some(result)) => CliVersionProbeOutcome::Nonzero(result),
        Ok(None) => CliVersionProbeOutcome::Timeout,
        Err(error) => {
            if is_missing_command_spawn_error(&error) {
                CliVersionProbeOutcome::Missing
            } else {
                CliVersionProbeOutcome::Failure(error)
            }
        }
    }
}

fn precheck_path_version_probe(binary: &str) -> Option<CliVersionProbeOutcome> {
    if !binary.contains('/') && !binary.contains(char::from(92)) {
        return None;
    }
    let path = std::path::Path::new(binary);
    if !path.is_file() {
        return Some(CliVersionProbeOutcome::Missing);
    }
    #[cfg(windows)]
    if invalid_windows_pe_image(path) {
        return Some(CliVersionProbeOutcome::Failure(
            "executable is not a valid Windows PE image".to_string(),
        ));
    }
    None
}

fn probe_claude_version(
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
) -> CliVersionProbeOutcome {
    // Path-like executables can be classified before shell wrapping. Bare
    // commands must still be spawned with the instance environment: upstream
    // resolves them in that child environment and maps cmd-shim 9009 output
    // back to ENOENT.
    if let Some(outcome) = precheck_path_version_probe(binary) {
        return outcome;
    }
    classify_version_command(
        crate::claude_runner::claude_version_command(binary, Some(&instance.instance_id)),
        std::time::Duration::from_secs(20),
    )
}

const SAFE_INHERITED_PROBE_ENV_KEYS: &[&str] = &[
    "ALL_PROXY", "CI", "COLORTERM", "COMSPEC", "FORCE_COLOR", "HTTP_PROXY",
    "HTTPS_PROXY", "LANG", "LANGUAGE", "NODE_EXTRA_CA_CERTS", "NO_COLOR", "NO_PROXY",
    "REQUESTS_CA_BUNDLE", "CURL_CA_BUNDLE", "GIT_SSL_CAINFO", "PATH", "PATHEXT",
    "SHELL", "SSL_CERT_DIR", "SSL_CERT_FILE", "SYSTEMROOT", "TEMP", "TERM", "TMP",
    "TMPDIR", "TZ", "WINDIR", "XDG_RUNTIME_DIR",
];

const INHERITED_NATIVE_CAPABILITY_KEYS: &[&str] = &[
    "BUN_OPTIONS",
    "ELECTRON_RUN_AS_NODE",
    "NODE_OPTIONS",
    "NODE_PATH",
    "NODE_REPL_SANDBOX_ALLOWED_UNIX_SOCKETS",
];

const MODEL_PROVIDER_ACCOUNT_ENV_KEYS: &[&str] = &[
    "COPILOT_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN", "ANTHROPIC_OAUTH_TOKEN",
    "ANTHROPIC_API_KEY", "OPENAI_API_KEY", "AZURE_OPENAI_API_KEY", "DEEPSEEK_API_KEY",
    "GEMINI_API_KEY", "GOOGLE_CLOUD_API_KEY", "GROQ_API_KEY", "CEREBRAS_API_KEY",
    "XAI_API_KEY", "OPENROUTER_API_KEY", "AI_GATEWAY_API_KEY", "ZAI_API_KEY",
    "MISTRAL_API_KEY", "MINIMAX_API_KEY", "MINIMAX_CN_API_KEY", "MOONSHOT_API_KEY",
    "HF_TOKEN", "FIREWORKS_API_KEY", "OPENCODE_API_KEY", "KIMI_API_KEY",
    "CLOUDFLARE_API_KEY", "XIAOMI_API_KEY", "XIAOMI_TOKEN_PLAN_CN_API_KEY",
    "XIAOMI_TOKEN_PLAN_AMS_API_KEY", "XIAOMI_TOKEN_PLAN_SGP_API_KEY",
    "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL", "OPENAI_API_BASE", "OPENAI_BASE_URL",
    "OPENAI_ORGANIZATION", "OPENAI_ORG_ID", "OPENAI_PROJECT", "AZURE_OPENAI_ENDPOINT",
    "AZURE_OPENAI_API_VERSION", "GOOGLE_API_KEY", "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT", "GOOGLE_CLOUD_LOCATION", "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GCLOUD_PROJECT", "CLOUDSDK_CONFIG", "GOOGLE_GENAI_USE_VERTEXAI",
    "GOOGLE_GENAI_API_VERSION", "GOOGLE_GEMINI_BASE_URL", "GOOGLE_VERTEX_BASE_URL",
    "AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK", "AWS_PROFILE", "AWS_REGION", "AWS_DEFAULT_REGION",
    "AWS_CONFIG_FILE", "AWS_SHARED_CREDENTIALS_FILE", "AWS_ROLE_ARN",
    "AWS_ROLE_SESSION_NAME", "AWS_WEB_IDENTITY_TOKEN_FILE",
    "AWS_CONTAINER_CREDENTIALS_FULL_URI", "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN", "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
];

const MODEL_PROVIDER_ACCOUNT_ENV_PREFIXES: &[&str] = &[
    "AI_GATEWAY_", "ANTHROPIC_", "AWS_", "AZURE_OPENAI_", "CEREBRAS_", "CLOUDFLARE_",
    "COHERE_", "COPILOT_", "DEEPSEEK_", "FIREWORKS_", "GEMINI_", "GITHUB_", "GOOGLE_",
    "GROQ_", "HF_", "HUGGINGFACE_", "KIMI_", "MINIMAX_", "MISTRAL_", "MOONSHOT_",
    "OPENAI_", "OPENCODE_", "OPENROUTER_", "PERPLEXITY_", "TOGETHER_", "VERCEL_AI_",
    "XAI_", "XIAOMI_", "ZAI_",
];

const MODEL_PROVIDER_ACCOUNT_ENV_SUFFIXES: &[&str] = &[
    "_ACCESS_TOKEN", "_ACCOUNT_ID", "_API_KEY", "_API_TOKEN", "_API_VERSION",
    "_AUTH_TOKEN", "_BASE_URL", "_BEARER_TOKEN", "_CLIENT_SECRET", "_DEPLOYMENT_NAME_MAP",
    "_ENDPOINT", "_GATEWAY_ID", "_ORG_ID", "_PROJECT_ID", "_RESOURCE_NAME",
];

const PROVIDER_OWNED_PATH_ENV_KEYS: &[&str] = &[
    "HOME", "USERPROFILE", "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME",
    "XDG_STATE_HOME", "CURSOR_CONFIG_DIR", "GROK_HOME", "GROK_AUTH_PATH",
    "PI_CODING_AGENT_DIR", "PI_CODING_AGENT_SESSION_DIR",
];

fn normalized_probe_env_key(key: &str) -> String {
    if cfg!(windows) {
        key.to_uppercase()
    } else {
        key.to_string()
    }
}

fn insert_probe_env(
    env: &mut std::collections::BTreeMap<String, String>,
    key: &str,
    value: &str,
) {
    env.insert(normalized_probe_env_key(key), value.to_string());
}

fn current_probe_process_environment() -> std::collections::BTreeMap<String, String> {
    let mut env = std::collections::BTreeMap::new();
    for (key, value) in std::env::vars() {
        insert_probe_env(&mut env, &key, &value);
    }
    env
}

fn probe_environment_from_pairs(
    pairs: &[(String, String)],
) -> std::collections::BTreeMap<String, String> {
    let mut env = std::collections::BTreeMap::new();
    for (key, value) in pairs {
        insert_probe_env(&mut env, key, value);
    }
    env
}

fn probe_credential_key_granted(provider: &str, key: &str) -> bool {
    let key = key.trim().to_uppercase();
    match provider {
        "acp" | "codex" | "opencode" | "pi" | "omp" => true,
        "antigravity" => matches!(
            key.as_str(),
            "GEMINI_API_KEY" | "GOOGLE_API_KEY" | "GOOGLE_APPLICATION_CREDENTIALS"
        ),
        "claudeAgent" | "claude" => matches!(
            key.as_str(),
            "ANTHROPIC_API_KEY"
                | "ANTHROPIC_AUTH_TOKEN"
                | "CLAUDE_CODE_OAUTH_TOKEN"
                | "AWS_ACCESS_KEY_ID"
                | "AWS_SECRET_ACCESS_KEY"
                | "AWS_SESSION_TOKEN"
                | "GOOGLE_APPLICATION_CREDENTIALS"
        ),
        "cursor" => key == "CURSOR_API_KEY",
        "devin" | "devinCloud" => matches!(key.as_str(), "DEVIN_API_KEY" | "WINDSURF_API_KEY"),
        "droid" => key == "FACTORY_API_KEY",
        "grok" => matches!(key.as_str(), "XAI_API_KEY" | "GROK_CODE_XAI_API_KEY"),
        _ => false,
    }
}

fn provider_child_probe_environment(
    provider: &str,
    mut base: std::collections::BTreeMap<String, String>,
) -> std::collections::BTreeMap<String, String> {
    let test_harness = base
        .get(&normalized_probe_env_key("VITEST"))
        .is_some_and(|value| !value.is_empty());
    base.retain(|key, _| {
        if key.starts_with("SYNARA_")
            && !(test_harness && (key.starts_with("SYNARA_FAKE_") || key.starts_with("SYNARA_ACP_")))
        {
            return false;
        }
        if INHERITED_NATIVE_CAPABILITY_KEYS.contains(&key.as_str()) {
            return false;
        }
        if crate::provider_env::PROVIDER_CREDENTIAL_KEYS
            .iter()
            .any(|credential| credential.eq_ignore_ascii_case(key))
            && !probe_credential_key_granted(provider, key)
        {
            return false;
        }
        true
    });
    base
}

fn model_provider_account_env_key(key: &str) -> bool {
    MODEL_PROVIDER_ACCOUNT_ENV_KEYS.contains(&key)
        || MODEL_PROVIDER_ACCOUNT_ENV_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
        || MODEL_PROVIDER_ACCOUNT_ENV_SUFFIXES
            .iter()
            .any(|suffix| key.ends_with(suffix))
}

fn provider_account_env_key(driver: &str, raw_key: &str) -> bool {
    let key = raw_key.to_uppercase();
    match driver {
        "cursor" => key == "CURSOR_API_KEY" || key.starts_with("CURSOR_"),
        "antigravity" => {
            matches!(
                key.as_str(),
                "GOOGLE_API_KEY"
                    | "GOOGLE_APPLICATION_CREDENTIALS"
                    | "GOOGLE_CLOUD_PROJECT"
                    | "GOOGLE_CLOUD_LOCATION"
                    | "GOOGLE_CLOUD_QUOTA_PROJECT"
                    | "GCLOUD_PROJECT"
                    | "CLOUDSDK_CONFIG"
                    | "GOOGLE_GEMINI_BASE_URL"
                    | "GOOGLE_VERTEX_BASE_URL"
            ) || key.starts_with("GEMINI_")
                || key.starts_with("GOOGLE_GENAI_")
        }
        "grok" => {
            matches!(
                key.as_str(),
                "XAI_API_KEY" | "XAI_API_BASE_URL" | "GROK_CODE_XAI_API_KEY"
            ) || key.starts_with("XAI_")
                || key.starts_with("GROK_CODE_")
        }
        "opencode" => model_provider_account_env_key(&key),
        "pi" => model_provider_account_env_key(&key) || key.starts_with("PI_"),
        "omp" => {
            model_provider_account_env_key(&key)
                || key.starts_with("PI_")
                || key.starts_with("OMP_")
        }
        _ => false,
    }
}

pub(crate) fn probe_path_is_absolute(value: &str) -> bool {
    if std::path::Path::new(value).is_absolute() {
        return true;
    }
    if cfg!(windows) {
        let chars: Vec<char> = value.chars().take(3).collect();
        return (value.starts_with('/') || value.starts_with('\\'))
            || (chars.len() >= 3
                && chars[0].is_ascii_alphabetic()
                && chars[1] == ':'
                && matches!(chars[2], '\\' | '/'));
    }
    false
}

fn sanitized_selected_probe_environment(
    input: std::collections::BTreeMap<String, String>,
) -> std::collections::BTreeMap<String, String> {
    let mut selected = input;
    for key in PROVIDER_OWNED_PATH_ENV_KEYS {
        let key = normalized_probe_env_key(key);
        if let Some(value) = selected.get(&key).cloned() {
            let trimmed = value.trim();
            if trimmed.is_empty() || !probe_path_is_absolute(trimmed) {
                selected.remove(&key);
            } else if trimmed.len() != value.len() {
                selected.insert(key, trimmed.to_string());
            }
        }
    }
    selected
}

fn expand_probe_account_home_path(input: &str, home_dir: &str) -> String {
    if input == "~" {
        return home_dir.to_string();
    }
    if !input.starts_with("~/") && !input.starts_with("~\\") {
        return input.to_string();
    }
    let mut out = std::path::PathBuf::from(home_dir);
    for segment in input[2..]
        .split(['/', '\\'])
        .filter(|segment| !segment.is_empty())
    {
        out.push(segment);
    }
    out.to_string_lossy().to_string()
}

fn probe_instance_home_scope(instance_id: &str) -> String {
    format!(
        "instance-{}",
        instance_id
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    )
}

pub(crate) fn provider_isolated_probe_home_path(driver: &str, instance_id: &str) -> String {
    let driver_dir = if driver == "antigravity" {
        "gemini"
    } else {
        driver
    };
    let path = std::path::PathBuf::from(state_dir())
        .join("provider-homes")
        .join(driver_dir)
        .join(probe_instance_home_scope(instance_id))
        .to_string_lossy()
        .to_string();
    if cfg!(windows) {
        path.replace('/', "\\")
    } else {
        path
    }
}

fn provider_probe_home_environment(
    home_path: &str,
) -> std::collections::BTreeMap<String, String> {
    let mut env = std::collections::BTreeMap::new();
    let home = std::path::PathBuf::from(home_path);
    insert_probe_env(&mut env, "HOME", home_path);
    insert_probe_env(
        &mut env,
        "XDG_CACHE_HOME",
        &home.join(".cache").to_string_lossy(),
    );
    insert_probe_env(
        &mut env,
        "XDG_CONFIG_HOME",
        &home.join(".config").to_string_lossy(),
    );
    insert_probe_env(
        &mut env,
        "XDG_DATA_HOME",
        &home.join(".local").join("share").to_string_lossy(),
    );
    insert_probe_env(
        &mut env,
        "XDG_STATE_HOME",
        &home.join(".local").join("state").to_string_lossy(),
    );
    #[cfg(windows)]
    {
        insert_probe_env(&mut env, "USERPROFILE", home_path);
        let appdata = home.join("AppData");
        insert_probe_env(
            &mut env,
            "APPDATA",
            &appdata.join("Roaming").to_string_lossy(),
        );
        insert_probe_env(
            &mut env,
            "LOCALAPPDATA",
            &appdata.join("Local").to_string_lossy(),
        );
        let chars: Vec<char> = home_path.chars().collect();
        if chars.len() >= 3
            && chars[0].is_ascii_alphabetic()
            && chars[1] == ':'
            && matches!(chars[2], '\\' | '/')
        {
            insert_probe_env(&mut env, "HOMEDRIVE", &chars[..2].iter().collect::<String>());
            let homepath: String = chars[2..].iter().collect();
            insert_probe_env(&mut env, "HOMEPATH", &homepath);
        }
    }
    env
}

fn private_probe_home_directories(home_path: &str) -> Vec<String> {
    let home = std::path::PathBuf::from(home_path);
    let mut directories = vec![
        home_path.to_string(),
        home.join(".cache").to_string_lossy().to_string(),
        home.join(".config").to_string_lossy().to_string(),
        home.join(".local").join("share").to_string_lossy().to_string(),
        home.join(".local").join("state").to_string_lossy().to_string(),
        home.join(".cursor").to_string_lossy().to_string(),
    ];
    #[cfg(windows)]
    {
        directories.push(
            home.join("AppData")
                .join("Roaming")
                .to_string_lossy()
                .to_string(),
        );
        directories.push(
            home.join("AppData")
                .join("Local")
                .to_string_lossy()
                .to_string(),
        );
    }
    directories
        .into_iter()
        .filter(|directory| probe_path_is_absolute(directory))
        .collect()
}

fn ensure_private_probe_home(home_path: &str) -> Result<(), String> {
    for directory in private_probe_home_directories(home_path) {
        std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

fn account_isolated_probe_driver(driver: &str) -> bool {
    matches!(
        driver,
        "antigravity" | "cursor" | "grok" | "opencode" | "pi" | "omp"
    )
}

fn build_provider_probe_environment_with_child_filter(
    driver: &str,
    instance: &crate::provider_instances::ResolvedInstance,
    child_filter_provider: &str,
) -> Result<Vec<(String, String)>, String> {
    build_provider_probe_environment_internal(driver, instance, child_filter_provider, true)
}

fn build_provider_probe_environment_internal(
    driver: &str,
    instance: &crate::provider_instances::ResolvedInstance,
    child_filter_provider: &str,
    prepare_home: bool,
) -> Result<Vec<(String, String)>, String> {
    let selected_pairs = crate::provider_instances::instance_start_environment(instance);
    let mut selected = probe_environment_from_pairs(&selected_pairs);
    if driver == "antigravity" {
        let home_key = normalized_probe_env_key("HOME");
        if let Some(home) = selected.get(&home_key).cloned() {
            selected.insert(home_key, expand_probe_account_home_path(&home, &mcp_home_dir()));
        }
    }

    if !account_isolated_probe_driver(driver) {
        let mut env = current_probe_process_environment();
        for (key, value) in selected {
            env.insert(key, value);
        }
        return Ok(provider_child_probe_environment(child_filter_provider, env)
            .into_iter()
            .collect());
    }

    let nondefault_instance = instance.instance_id != driver;
    let isolates_account = instance.has_environment || nondefault_instance;
    if !isolates_account {
        let env = current_probe_process_environment();
        return Ok(provider_child_probe_environment(child_filter_provider, env)
            .into_iter()
            .collect());
    }

    let process_env = current_probe_process_environment();
    let mut env = std::collections::BTreeMap::new();
    for (key, value) in &process_env {
        let comparison = key.to_uppercase();
        if SAFE_INHERITED_PROBE_ENV_KEYS.contains(&comparison.as_str())
            || comparison.starts_with("LC_")
        {
            env.insert(key.clone(), value.clone());
        }
    }
    env.retain(|key, _| !provider_account_env_key(driver, key));

    let selected = sanitized_selected_probe_environment(selected);
    let home_key = normalized_probe_env_key("HOME");
    let userprofile_key = normalized_probe_env_key("USERPROFILE");
    let selected_home = selected
        .get(&home_key)
        .or_else(|| selected.get(&userprofile_key))
        .cloned();
    let home_path = selected_home
        .clone()
        .unwrap_or_else(|| provider_isolated_probe_home_path(driver, &instance.instance_id));
    if selected_home.is_none() && prepare_home {
        ensure_private_probe_home(&home_path)?;
    }
    for (key, value) in provider_probe_home_environment(&home_path) {
        env.insert(key, value);
    }
    if driver == "cursor" {
        let cursor_dir = std::path::PathBuf::from(&home_path)
            .join(".cursor")
            .to_string_lossy()
            .to_string();
        insert_probe_env(&mut env, "CURSOR_CONFIG_DIR", &cursor_dir);
    }

    for (key, value) in selected {
        env.insert(key, value);
    }

    if driver == "cursor" {
        insert_probe_env(&mut env, "AGENT_CLI_CREDENTIAL_STORE", "file");
    } else if driver == "antigravity" {
        insert_probe_env(&mut env, "AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "true");
    } else if driver == "grok" {
        let effective_home = env
            .get(&home_key)
            .or_else(|| env.get(&userprofile_key))
            .cloned();
        if let Some(effective_home) = effective_home {
            let grok_home_key = normalized_probe_env_key("GROK_HOME");
            if !env.contains_key(&grok_home_key) {
                let grok_home = std::path::PathBuf::from(&effective_home)
                    .join(".grok")
                    .to_string_lossy()
                    .to_string();
                env.insert(grok_home_key.clone(), grok_home);
            }
            let auth_key = normalized_probe_env_key("GROK_AUTH_PATH");
            if !env.contains_key(&auth_key) {
                if let Some(grok_home) = env.get(&grok_home_key).cloned() {
                    let auth_path = std::path::PathBuf::from(grok_home)
                        .join("auth.json")
                        .to_string_lossy()
                        .to_string();
                    env.insert(auth_key, auth_path);
                }
            }
        }
    }

    Ok(provider_child_probe_environment(child_filter_provider, env)
        .into_iter()
        .collect())
}

fn build_provider_probe_environment(
    driver: &str,
    instance: &crate::provider_instances::ResolvedInstance,
) -> Result<Vec<(String, String)>, String> {
    build_provider_probe_environment_with_child_filter(driver, instance, driver)
}

/// Prepared child environment for an ACP provider launch. Cursor and Grok use
/// upstream's generic ACP final environment filter; the other dedicated
/// adapters pre-filter with their provider-specific credential grant first.
pub(crate) fn provider_process_environment(
    instance: &crate::provider_instances::ResolvedInstance,
) -> Result<Vec<(String, String)>, String> {
    let child_filter_provider = match instance.driver.as_str() {
        "cursor" | "grok" => "acp",
        driver => driver,
    };
    build_provider_probe_environment_with_child_filter(
        &instance.driver,
        instance,
        child_filter_provider,
    )
}

/// Environment-only metadata probe matching upstream `buildProviderProcessEnv`
/// with `skipHomePreparation: true`: the same isolated home and selected
/// environment, without creating directories as a side effect.
pub(crate) fn provider_fingerprint_environment(
    instance: &crate::provider_instances::ResolvedInstance,
) -> Result<Vec<(String, String)>, String> {
    let child_filter_provider = match instance.driver.as_str() {
        "cursor" | "grok" => "acp",
        driver => driver,
    };
    build_provider_probe_environment_internal(
        &instance.driver,
        instance,
        child_filter_provider,
        false,
    )
}

fn provider_probe_command_from_environment(
    mut command: std::process::Command,
    args: &[&str],
    extra_environment: &[(&str, &str)],
) -> std::process::Command {
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (key, value) in extra_environment {
        command.env(key, value);
    }
    command
}

fn provider_probe_command(
    binary: &str,
    args: &[&str],
    instance: &crate::provider_instances::ResolvedInstance,
    extra_environment: &[(&str, &str)],
) -> std::process::Command {
    let environment = build_provider_probe_environment(&instance.driver, instance)
        .unwrap_or_else(|_| Vec::new());
    provider_probe_command_from_environment(
        crate::acp_runner::provider_process_command_in_environment(binary, &environment, None),
        args,
        extra_environment,
    )
}

fn probe_provider_cli_version(
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
    timeout: std::time::Duration,
) -> CliVersionProbeOutcome {
    if let Some(outcome) = precheck_path_version_probe(binary) {
        return outcome;
    }
    classify_version_command(
        provider_probe_command(binary, &["--version"], instance, &[]),
        timeout,
    )
}

fn probe_droid_version(
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
) -> CliVersionProbeOutcome {
    if let Some(outcome) = precheck_path_version_probe(binary) {
        return outcome;
    }
    classify_version_command(
        provider_probe_command(binary, &["--version"], instance, &[]),
        std::time::Duration::from_secs(4),
    )
}

fn provider_instance_environment_value(
    instance: &crate::provider_instances::ResolvedInstance,
    key: &str,
) -> Option<String> {
    let mut value = std::env::var(key).ok();
    for (name, override_value) in crate::provider_instances::instance_start_environment(instance) {
        if name.eq_ignore_ascii_case(key) {
            value = Some(override_value);
        }
    }
    value.filter(|value| !value.trim().is_empty())
}

fn droid_probe_has_api_key(instance: &crate::provider_instances::ResolvedInstance) -> bool {
    provider_instance_environment_value(instance, "FACTORY_API_KEY").is_some()
}

fn provider_probe_environment_value(
    instance: &crate::provider_instances::ResolvedInstance,
    key: &str,
) -> Option<String> {
    let expected = normalized_probe_env_key(key);
    build_provider_probe_environment(&instance.driver, instance)
        .ok()?
        .into_iter()
        .find(|(name, _)| *name == expected)
        .map(|(_, value)| value)
        .filter(|value| !value.trim().is_empty())
}

fn grok_probe_has_api_key(instance: &crate::provider_instances::ResolvedInstance) -> bool {
    provider_probe_environment_value(instance, "XAI_API_KEY").is_some()
        || provider_probe_environment_value(instance, "GROK_CODE_XAI_API_KEY").is_some()
}

fn grok_home_path(instance: &crate::provider_instances::ResolvedInstance) -> Option<std::path::PathBuf> {
    if let Some(home) = provider_probe_environment_value(instance, "GROK_HOME") {
        return Some(std::path::PathBuf::from(home));
    }
    std::env::var("USERPROFILE")
        .ok()
        .filter(|home| !home.trim().is_empty())
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .filter(|home| !home.trim().is_empty())
        })
        .or_else(|| {
            let drive = std::env::var("HOMEDRIVE").ok()?;
            let path = std::env::var("HOMEPATH").ok()?;
            if drive.trim().is_empty() || path.trim().is_empty() {
                None
            } else {
                Some(format!("{drive}{path}"))
            }
        })
        .map(|home| std::path::PathBuf::from(home).join(".grok"))
}

fn grok_jwt_expires_ms(token: &str) -> Option<i64> {
    decode_jwt_claims(token)?
        .get("exp")
        .and_then(Value::as_i64)
        .map(|seconds| seconds.saturating_mul(1000))
}

fn grok_session_expires_ms(session: &serde_json::Map<String, Value>, access_token: &str) -> Option<i64> {
    grok_jwt_expires_ms(access_token).or_else(|| {
        json_string(session.get("expires_at")).and_then(|value| {
            chrono::DateTime::parse_from_rfc3339(&value)
                .ok()
                .map(|date| date.timestamp_millis())
        })
    })
}

fn pick_grok_auth_session(auth: &Value) -> Option<serde_json::Map<String, Value>> {
    let record = auth.as_object()?;
    let mut keys = Vec::new();
    if let Some(key) = record.keys().find(|key| key.starts_with("https://auth.x.ai")) {
        keys.push(key.clone());
    } else if let Some(key) = record.keys().find(|key| key.as_str() == "https://accounts.x.ai/sign-in") {
        keys.push(key.clone());
    }
    for key in record.keys() {
        if !keys.iter().any(|existing| existing == key) {
            keys.push(key.clone());
        }
    }
    for key in keys {
        if let Some(session) = record.get(&key).and_then(Value::as_object) {
            if json_string(session.get("key")).is_some() {
                return Some(session.clone());
            }
        }
    }
    None
}

fn grok_cached_login_valid(instance: &crate::provider_instances::ResolvedInstance) -> bool {
    let path = grok_home_path(instance).map(|home| home.join("auth.json"));
    let Some(auth) = path
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|content| serde_json::from_str::<Value>(&content).ok())
    else {
        return false;
    };
    let Some(session) = pick_grok_auth_session(&auth) else {
        return false;
    };
    let Some(access_token) = json_string(session.get("key")) else {
        return false;
    };
    let expired = grok_session_expires_ms(&session, &access_token).is_some_and(|expires_at| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0);
        expires_at <= now
    });
    !expired || json_string(session.get("refresh_token")).is_some()
}

fn cursor_probe_command(
    binary: &str,
    args: &[&str],
    instance: &crate::provider_instances::ResolvedInstance,
) -> std::process::Command {
    let environment = build_provider_probe_environment(&instance.driver, instance)
        .unwrap_or_else(|_| Vec::new());
    provider_probe_command_from_environment(
        crate::acp_runner::provider_cursor_process_command_in_environment(
            binary,
            &environment,
            None,
        ),
        args,
        &[
            ("NO_BROWSER", "true"),
            ("BROWSER", "www-browser"),
            ("CI", "true"),
            ("DEBIAN_FRONTEND", "noninteractive"),
        ],
    )
}

fn probe_cursor_version(
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
) -> CliVersionProbeOutcome {
    if let Some(outcome) = precheck_path_version_probe(binary) {
        return outcome;
    }
    classify_version_command(
        cursor_probe_command(binary, &["--version"], instance),
        std::time::Duration::from_secs(4),
    )
}

fn probe_cursor_command(
    binary: &str,
    args: &[&str],
    instance: &crate::provider_instances::ResolvedInstance,
) -> Result<Option<CliCommandResult>, String> {
    run_command_with_timeout(
        cursor_probe_command(binary, args, instance),
        std::time::Duration::from_secs(4),
    )
}

struct CursorAuthParse {
    status: &'static str,
    auth_status: &'static str,
    message: Option<String>,
}

fn parse_cursor_auth_status(result: &CliCommandResult) -> CursorAuthParse {
    let output = format!("{}\n{}", result.stdout, result.stderr);
    let lower = output.to_lowercase();
    if lower.contains("unknown command")
        || lower.contains("unrecognized command")
        || lower.contains("unexpected argument")
    {
        return CursorAuthParse {
            status: "warning",
            auth_status: "unknown",
            message: Some(
                "Cursor Agent authentication status command is unavailable in this Cursor Agent version."
                    .to_string(),
            ),
        };
    }
    if lower.contains("authentication required")
        || lower.contains("not logged in")
        || lower.contains("not authenticated")
        || lower.contains("unauthenticated")
        || lower.contains("login required")
        || lower.contains("run 'agent login'")
        || lower.contains("run `agent login`")
        || lower.contains("run cursor-agent login")
    {
        return CursorAuthParse {
            status: "error",
            auth_status: "unauthenticated",
            message: Some(
                "Cursor Agent is not authenticated. Run `cursor-agent login` and try again.".to_string(),
            ),
        };
    }
    if lower.contains("logged in")
        || lower.contains("login successful")
        || lower.contains("authenticated")
    {
        return CursorAuthParse {
            status: "ready",
            auth_status: "authenticated",
            message: None,
        };
    }
    if result.code == 0 {
        return CursorAuthParse {
            status: "warning",
            auth_status: "unknown",
            message: Some(
                "Cursor Agent is installed, but Synara could not verify authentication status.".to_string(),
            ),
        };
    }
    let detail = detail_from_command_result(result);
    CursorAuthParse {
        status: "warning",
        auth_status: "unknown",
        message: Some(match detail {
            Some(detail) => format!("Could not verify Cursor Agent authentication status. {detail}"),
            None => "Could not verify Cursor Agent authentication status.".to_string(),
        }),
    }
}

fn cursor_models_output_has_models(output: &str) -> bool {
    output
        .lines()
        .any(|line| !line.trim().is_empty() && line.contains(" - "))
}

fn clear_cursor_probe_metadata(snap: &mut Value) {
    clear_provider_probe_metadata(snap);
    if let Some(object) = snap.as_object_mut() {
        object.remove("voiceTranscriptionAvailable");
    }
}

fn apply_cursor_probe_result(
    snap: &mut Value,
    probe: &CliVersionProbeOutcome,
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
    settings: &Value,
) {
    snap["checkedAt"] = json!(iso_now());
    let failure = match probe {
        CliVersionProbeOutcome::Missing => Some((
            "Cursor Agent CLI (`cursor-agent`) is not installed or not on PATH.".to_string(),
            true,
        )),
        CliVersionProbeOutcome::Failure(error) => Some((
            format!("Failed to execute Cursor Agent CLI health check: {error}."),
            false,
        )),
        CliVersionProbeOutcome::Timeout => Some((
            "Cursor Agent CLI is installed but failed to run. Timed out while running command.".to_string(),
            false,
        )),
        CliVersionProbeOutcome::Nonzero(result) => {
            let detail = detail_from_command_result(result);
            Some((
                match detail {
                    Some(detail) => format!("Cursor Agent CLI is installed but failed to run. {detail}"),
                    None => "Cursor Agent CLI is installed but failed to run.".to_string(),
                },
                false,
            ))
        }
        CliVersionProbeOutcome::Success(_) => None,
    };
    if let Some((message, explicit_missing)) = failure {
        snap["status"] = json!("error");
        snap["available"] = json!(false);
        snap["authStatus"] = json!("unknown");
        if let Some(object) = snap.as_object_mut() {
            object.remove("version");
            object.remove("installedVersion");
            if explicit_missing {
                object.insert("installed".to_string(), json!(false));
            } else {
                object.remove("installed");
            }
        }
        clear_cursor_probe_metadata(snap);
        snap["versionAdvisory"] = make_suppressed_provider_version_advisory(snap, None);
        snap["message"] = json!(message);
        return;
    }

    let version = probed_cli_version(probe);
    snap["installed"] = json!(true);
    if let Some(version) = version.as_deref() {
        snap["version"] = json!(version);
        snap["installedVersion"] = json!(version);
    } else if let Some(object) = snap.as_object_mut() {
        object.remove("version");
        object.remove("installedVersion");
    }
    clear_cursor_probe_metadata(snap);

    let auth_result = match probe_cursor_command(binary, &["status"], instance) {
        Err(error) => {
            snap["status"] = json!("warning");
            snap["available"] = json!(true);
            snap["authStatus"] = json!("unknown");
            snap["message"] = json!(format!(
                "Could not verify Cursor Agent authentication status: {error}."
            ));
            apply_provider_version_advisory(snap, "cursor", binary, version.as_deref(), settings);
            return;
        }
        Ok(None) => {
            snap["status"] = json!("warning");
            snap["available"] = json!(true);
            snap["authStatus"] = json!("unknown");
            snap["message"] = json!(
                "Could not verify Cursor Agent authentication status. Timed out while running command."
            );
            apply_provider_version_advisory(snap, "cursor", binary, version.as_deref(), settings);
            return;
        }
        Ok(Some(result)) => result,
    };
    let auth = parse_cursor_auth_status(&auth_result);
    if auth.auth_status != "authenticated" {
        snap["status"] = json!(auth.status);
        snap["available"] = json!(true);
        snap["authStatus"] = json!(auth.auth_status);
        if let Some(message) = auth.message {
            snap["message"] = json!(message);
        } else if let Some(object) = snap.as_object_mut() {
            object.remove("message");
        }
        apply_provider_version_advisory(snap, "cursor", binary, version.as_deref(), settings);
        return;
    }

    let models_result = match probe_cursor_command(binary, &["models"], instance) {
        Err(error) => {
            snap["status"] = json!("warning");
            snap["available"] = json!(true);
            snap["authStatus"] = json!("authenticated");
            snap["message"] = json!(format!(
                "Cursor Agent is authenticated, but model discovery failed: {error}."
            ));
            apply_provider_version_advisory(snap, "cursor", binary, version.as_deref(), settings);
            return;
        }
        Ok(None) => {
            snap["status"] = json!("warning");
            snap["available"] = json!(true);
            snap["authStatus"] = json!("authenticated");
            snap["message"] = json!(
                "Cursor Agent is authenticated, but model discovery timed out before Synara could verify available models."
            );
            apply_provider_version_advisory(snap, "cursor", binary, version.as_deref(), settings);
            return;
        }
        Ok(Some(result)) => result,
    };
    let models_output = format!("{}\n{}", models_result.stdout, models_result.stderr);
    let model_auth = parse_cursor_auth_status(&models_result);
    if model_auth.auth_status == "unauthenticated" {
        snap["status"] = json!(model_auth.status);
        snap["available"] = json!(true);
        snap["authStatus"] = json!(model_auth.auth_status);
        if let Some(message) = model_auth.message {
            snap["message"] = json!(message);
        } else if let Some(object) = snap.as_object_mut() {
            object.remove("message");
        }
        apply_provider_version_advisory(snap, "cursor", binary, version.as_deref(), settings);
        return;
    }
    if models_output.to_lowercase().contains("no models available") {
        snap["status"] = json!("error");
        snap["available"] = json!(false);
        snap["authStatus"] = json!("authenticated");
        snap["message"] = json!(
            "Cursor Agent is authenticated, but it reports no models available for this account."
        );
        apply_provider_version_advisory(snap, "cursor", binary, version.as_deref(), settings);
        return;
    }
    if models_result.code != 0 {
        let detail = detail_from_command_result(&models_result);
        snap["status"] = json!("warning");
        snap["available"] = json!(true);
        snap["authStatus"] = json!("authenticated");
        snap["message"] = json!(match detail {
            Some(detail) => format!(
                "Cursor Agent is authenticated, but model discovery failed. {detail}"
            ),
            None => "Cursor Agent is authenticated, but model discovery failed.".to_string(),
        });
        apply_provider_version_advisory(snap, "cursor", binary, version.as_deref(), settings);
        return;
    }
    if !cursor_models_output_has_models(&models_output) {
        snap["status"] = json!("warning");
        snap["available"] = json!(true);
        snap["authStatus"] = json!("authenticated");
        snap["message"] = json!(
            "Cursor Agent is authenticated, but model discovery returned no recognizable model rows."
        );
        apply_provider_version_advisory(snap, "cursor", binary, version.as_deref(), settings);
        return;
    }

    snap["status"] = json!("ready");
    snap["available"] = json!(true);
    snap["authStatus"] = json!("authenticated");
    if let Some(object) = snap.as_object_mut() {
        object.remove("message");
    }
    apply_provider_version_advisory(snap, "cursor", binary, version.as_deref(), settings);
}

fn apply_grok_probe_result(
    snap: &mut Value,
    probe: &CliVersionProbeOutcome,
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
    settings: &Value,
) {
    snap["checkedAt"] = json!(iso_now());
    let failure = match probe {
        CliVersionProbeOutcome::Missing => Some((
            "Grok CLI (`grok`) is not installed or not on PATH.".to_string(),
            true,
        )),
        CliVersionProbeOutcome::Failure(error) => Some((
            format!("Failed to execute Grok CLI health check: {error}."),
            false,
        )),
        CliVersionProbeOutcome::Timeout => Some((
            "Grok CLI is installed but failed to run. Timed out while running command.".to_string(),
            false,
        )),
        CliVersionProbeOutcome::Nonzero(result) => {
            let detail = detail_from_command_result(result);
            Some((
                match detail {
                    Some(detail) => format!("Grok CLI is installed but failed to run. {detail}"),
                    None => "Grok CLI is installed but failed to run.".to_string(),
                },
                false,
            ))
        }
        CliVersionProbeOutcome::Success(_) => None,
    };
    if let Some((message, explicit_missing)) = failure {
        snap["status"] = json!("error");
        snap["available"] = json!(false);
        snap["authStatus"] = json!("unknown");
        clear_provider_probe_metadata(snap);
        if let Some(object) = snap.as_object_mut() {
            object.remove("version");
            object.remove("installedVersion");
            object.remove("voiceTranscriptionAvailable");
            if explicit_missing {
                object.insert("installed".to_string(), json!(false));
            } else {
                object.remove("installed");
            }
        }
        snap["versionAdvisory"] = make_suppressed_provider_version_advisory(snap, None);
        snap["message"] = json!(message);
        return;
    }
    clear_provider_probe_metadata(snap);
    if let Some(object) = snap.as_object_mut() {
        object.remove("voiceTranscriptionAvailable");
    }
    let version = probed_cli_version(probe);
    snap["installed"] = json!(true);
    if let Some(version) = version.as_deref() {
        snap["version"] = json!(version);
        snap["installedVersion"] = json!(version);
    } else if let Some(object) = snap.as_object_mut() {
        object.remove("version");
        object.remove("installedVersion");
    }
    snap["status"] = json!("ready");
    snap["available"] = json!(true);
    if grok_probe_has_api_key(instance) {
        snap["authStatus"] = json!("authenticated");
        snap["authType"] = json!("apiKey");
        snap["authLabel"] = json!("xAI API Key");
        if let Some(object) = snap.as_object_mut() {
            object.remove("message");
        }
    } else if grok_cached_login_valid(instance) {
        snap["authStatus"] = json!("authenticated");
        snap["authType"] = json!("grokLogin");
        snap["authLabel"] = json!("Grok Account");
        if let Some(object) = snap.as_object_mut() {
            object.remove("message");
        }
    } else {
        snap["authStatus"] = json!("unknown");
        if let Some(object) = snap.as_object_mut() {
            object.remove("authType");
            object.remove("authLabel");
        }
        snap["message"] = json!(
            "Grok CLI is installed. Run `grok` to authenticate locally, or set XAI_API_KEY before starting a session."
        );
    }
    apply_provider_version_advisory(snap, "grok", binary, version.as_deref(), settings);
}

fn apply_droid_probe_result(
    snap: &mut Value,
    probe: &CliVersionProbeOutcome,
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
    settings: &Value,
) {
    snap["checkedAt"] = json!(iso_now());
    let failure = match probe {
        CliVersionProbeOutcome::Missing => Some((
            "Droid CLI (`droid`) is not installed or not on PATH.".to_string(),
            true,
        )),
        CliVersionProbeOutcome::Failure(error) => Some((
            format!("Failed to execute Droid CLI health check: {error}."),
            false,
        )),
        CliVersionProbeOutcome::Timeout => Some((
            "Droid CLI is installed but failed to run. Timed out while running command.".to_string(),
            false,
        )),
        CliVersionProbeOutcome::Nonzero(result) => {
            let detail = detail_from_command_result(result);
            Some((
                match detail {
                    Some(detail) => format!("Droid CLI is installed but failed to run. {detail}"),
                    None => "Droid CLI is installed but failed to run.".to_string(),
                },
                false,
            ))
        }
        CliVersionProbeOutcome::Success(_) => None,
    };
    if let Some((message, explicit_missing)) = failure {
        snap["status"] = json!("error");
        snap["available"] = json!(false);
        snap["authStatus"] = json!("unknown");
        if let Some(object) = snap.as_object_mut() {
            object.remove("version");
            object.remove("installedVersion");
            if explicit_missing {
                object.insert("installed".to_string(), json!(false));
            } else {
                object.remove("installed");
            }
        }
        clear_provider_probe_metadata(snap);
        snap["versionAdvisory"] = make_suppressed_provider_version_advisory(snap, None);
        snap["message"] = json!(message);
        return;
    }

    snap["installed"] = json!(true);
    snap["status"] = json!("ready");
    snap["available"] = json!(true);
    let version = match probe {
        CliVersionProbeOutcome::Success(result) => {
            parse_generic_cli_version_output(&format!("{}\n{}", result.stdout, result.stderr))
        }
        _ => None,
    };
    if let Some(version) = version.as_deref() {
        snap["version"] = json!(version);
        snap["installedVersion"] = json!(version);
    } else if let Some(object) = snap.as_object_mut() {
        object.remove("version");
        object.remove("installedVersion");
    }
    if droid_probe_has_api_key(instance) {
        snap["authStatus"] = json!("authenticated");
        snap["authType"] = json!("apiKey");
        snap["authLabel"] = json!("Factory API Key");
        if let Some(object) = snap.as_object_mut() {
            object.remove("message");
        }
    } else {
        snap["authStatus"] = json!("unknown");
        if let Some(object) = snap.as_object_mut() {
            object.remove("authType");
            object.remove("authLabel");
        }
        snap["message"] = json!(
            "Droid CLI is installed. Synara can use the CLI's cached device-pairing login; run `droid` to authenticate locally if needed, or set FACTORY_API_KEY."
        );
    }
    apply_provider_version_advisory(snap, "droid", binary, version.as_deref(), settings);
}

fn probe_antigravity_version(
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
) -> CliVersionProbeOutcome {
    if let Some(outcome) = precheck_path_version_probe(binary) {
        return outcome;
    }
    classify_version_command(
        provider_probe_command(
            binary,
            &["--version"],
            instance,
            &[
                ("NO_BROWSER", "true"),
                ("AGY_CLI_DISABLE_AUTO_UPDATE", "true"),
            ],
        ),
        std::time::Duration::from_secs(4),
    )
}

fn probe_antigravity_models(
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
) -> Option<CliCommandResult> {
    run_command_with_timeout(
        provider_probe_command(
            binary,
            &["models"],
            instance,
            &[
                ("NO_BROWSER", "true"),
                ("AGY_CLI_DISABLE_AUTO_UPDATE", "true"),
            ],
        ),
        std::time::Duration::from_secs(20),
    )
    .ok()
    .flatten()
}

fn antigravity_signed_out(output: &str) -> bool {
    let lower = output.to_lowercase();
    lower.contains("please sign in")
        || lower.contains("not signed in")
        || lower.contains("unauthorized")
        || lower.contains("authentication required")
}

fn apply_antigravity_probe_result(
    snap: &mut Value,
    probe: &CliVersionProbeOutcome,
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
    settings: &Value,
) {
    snap["checkedAt"] = json!(iso_now());
    let failure = match probe {
        CliVersionProbeOutcome::Missing => Some((
            "error",
            false,
            "Antigravity CLI (`agy`) is not installed or is not on PATH.".to_string(),
            true,
        )),
        CliVersionProbeOutcome::Failure(error) => Some((
            "error",
            false,
            format!("Antigravity CLI health check failed: {error}"),
            false,
        )),
        CliVersionProbeOutcome::Timeout => Some((
            "warning",
            true,
            "Antigravity CLI version check timed out.".to_string(),
            false,
        )),
        CliVersionProbeOutcome::Nonzero(result) => Some((
            "error",
            false,
            detail_from_command_result(result)
                .unwrap_or_else(|| "Antigravity CLI version check failed.".to_string()),
            false,
        )),
        CliVersionProbeOutcome::Success(_) => None,
    };
    if let Some((status, available, message, explicit_missing)) = failure {
        snap["status"] = json!(status);
        snap["available"] = json!(available);
        snap["authStatus"] = json!("unknown");
        if let Some(object) = snap.as_object_mut() {
            object.remove("version");
            object.remove("installedVersion");
            if explicit_missing {
                object.insert("installed".to_string(), json!(false));
            } else {
                object.remove("installed");
            }
        }
        clear_provider_probe_metadata(snap);
        snap["versionAdvisory"] = make_suppressed_provider_version_advisory(snap, None);
        snap["message"] = json!(message);
        return;
    }

    let version = match probe {
        CliVersionProbeOutcome::Success(result) => {
            parse_generic_cli_version_output(&format!("{}\n{}", result.stdout, result.stderr))
        }
        _ => None,
    };
    snap["installed"] = json!(true);
    if let Some(version) = version.as_deref() {
        snap["version"] = json!(version);
        snap["installedVersion"] = json!(version);
    } else if let Some(object) = snap.as_object_mut() {
        object.remove("version");
        object.remove("installedVersion");
    }
    if version.as_deref().is_some_and(|version| {
        compare_semverish(version, "1.5.0") == std::cmp::Ordering::Less
    }) {
        snap["status"] = json!("error");
        snap["available"] = json!(false);
        snap["authStatus"] = json!("unknown");
        clear_provider_probe_metadata(snap);
        snap["versionAdvisory"] = make_suppressed_provider_version_advisory(snap, None);
        snap["message"] = json!(format!(
            "Antigravity CLI {} is too old for Synara. Upgrade to 1.5.0 or newer.",
            version.as_deref().unwrap_or_default()
        ));
        return;
    }

    let models = probe_antigravity_models(binary, instance);
    let authenticated = models.as_ref().is_some_and(|result| {
        result.code == 0 && !result.stdout.trim().is_empty()
    });
    if authenticated {
        snap["status"] = json!("ready");
        snap["available"] = json!(true);
        snap["authStatus"] = json!("authenticated");
        snap["message"] = json!(
            "Antigravity CLI is installed, authenticated, and returned available models."
        );
    } else {
        let output = models.as_ref().map_or_else(String::new, |result| {
            format!("{}\n{}", result.stdout, result.stderr)
        });
        let signed_out = antigravity_signed_out(&output);
        snap["status"] = json!("warning");
        snap["available"] = json!(!signed_out);
        snap["authStatus"] = json!(if signed_out { "unauthenticated" } else { "unknown" });
        snap["message"] = json!(if signed_out {
            "Antigravity CLI is installed but not signed in. Sign in to use it."
        } else {
            "Antigravity CLI is installed, but Synara could not verify login by listing models."
        });
    }
    apply_provider_version_advisory(snap, "antigravity", binary, version.as_deref(), settings);
}

fn probe_opencode_version(
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
) -> CliVersionProbeOutcome {
    if let Some(outcome) = precheck_path_version_probe(binary) {
        return outcome;
    }
    classify_version_command(
        provider_probe_command(binary, &["--version"], instance, &[]),
        std::time::Duration::from_secs(20),
    )
}

fn expand_probe_home_path(binary: &str) -> String {
    if binary != "~" && !binary.starts_with("~/") && !binary.starts_with("~\\") {
        return binary.to_string();
    }
    let home = std::env::var("HOME")
        .ok()
        .or_else(|| std::env::var("USERPROFILE").ok())
        .unwrap_or_else(|| "~".to_string());
    crate::claude_environment::expand_account_home_path(binary, &home)
}

fn valid_opencode_server_url(server_url: &str) -> bool {
    let Some((scheme, rest)) = server_url.split_once("://") else {
        return false;
    };
    !scheme.trim().is_empty()
        && scheme
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
        && !rest.trim_matches('/').is_empty()
}

fn apply_opencode_external_server_status(snap: &mut Value, instance: &crate::provider_instances::ResolvedInstance) {
    let server_url = instance
        .config
        .get("serverUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("");
    snap["checkedAt"] = json!(iso_now());
    snap["authStatus"] = json!("unknown");
    if !valid_opencode_server_url(server_url) {
        snap["status"] = json!("error");
        snap["available"] = json!(false);
        if let Some(object) = snap.as_object_mut() {
            object.remove("version");
            object.remove("installedVersion");
            object.remove("authType");
            object.remove("authLabel");
        }
        snap["versionAdvisory"] = make_suppressed_provider_version_advisory(snap, None);
        snap["message"] = json!("Configured OpenCode server URL is invalid.");
        return;
    }
    let has_password = instance
        .config
        .get("serverPassword")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty());
    let experimental = instance
        .config
        .get("experimentalWebSockets")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    snap["status"] = json!("ready");
    snap["available"] = json!(true);
    snap["installed"] = json!(true);
    if has_password {
        snap["authType"] = json!("serverPassword");
        snap["authLabel"] = json!("Configured server password");
    } else if let Some(object) = snap.as_object_mut() {
        object.remove("authType");
        object.remove("authLabel");
    }
    if let Some(object) = snap.as_object_mut() {
        object.remove("version");
        object.remove("installedVersion");
    }
    snap["versionAdvisory"] = make_suppressed_provider_version_advisory(snap, None);
    snap["message"] = json!(format!(
        "OpenCode will use the configured server at {server_url}{}.",
        if experimental { " with experimental WebSockets enabled" } else { "" }
    ));
}

fn apply_opencode_probe_result(
    snap: &mut Value,
    probe: &CliVersionProbeOutcome,
    binary: &str,
    settings: &Value,
) {
    snap["checkedAt"] = json!(iso_now());
    let failure = match probe {
        CliVersionProbeOutcome::Missing => Some((
            "OpenCode CLI (`opencode`) is not installed or not on PATH.".to_string(),
            true,
        )),
        CliVersionProbeOutcome::Failure(error) => Some((
            format!("Failed to execute OpenCode CLI health check: {error}."),
            false,
        )),
        CliVersionProbeOutcome::Timeout => Some((
            "OpenCode CLI is installed but failed to run. Timed out while running command.".to_string(),
            false,
        )),
        CliVersionProbeOutcome::Nonzero(result) => {
            let detail = detail_from_command_result(result);
            Some((
                match detail {
                    Some(detail) => format!("OpenCode CLI is installed but failed to run. {detail}"),
                    None => "OpenCode CLI is installed but failed to run.".to_string(),
                },
                false,
            ))
        }
        CliVersionProbeOutcome::Success(_) => None,
    };
    if let Some((message, explicit_missing)) = failure {
        snap["status"] = json!("error");
        snap["available"] = json!(false);
        snap["authStatus"] = json!("unknown");
        if let Some(object) = snap.as_object_mut() {
            object.remove("version");
            object.remove("installedVersion");
            object.remove("authType");
            object.remove("authLabel");
            if explicit_missing {
                object.insert("installed".to_string(), json!(false));
            } else {
                object.remove("installed");
            }
        }
        snap["versionAdvisory"] = make_suppressed_provider_version_advisory(snap, None);
        snap["message"] = json!(message);
        return;
    }

    snap["installed"] = json!(true);
    snap["status"] = json!("ready");
    snap["available"] = json!(true);
    snap["authStatus"] = json!("unknown");
    if let Some(object) = snap.as_object_mut() {
        object.remove("authType");
        object.remove("authLabel");
    }
    let version = match probe {
        CliVersionProbeOutcome::Success(result) => {
            parse_generic_cli_version_output(&format!("{}\n{}", result.stdout, result.stderr))
        }
        _ => None,
    };
    if let Some(version) = version.as_deref() {
        snap["version"] = json!(version);
        snap["installedVersion"] = json!(version);
    } else if let Some(object) = snap.as_object_mut() {
        object.remove("version");
        object.remove("installedVersion");
    }
    snap["message"] = json!(
        "OpenCode CLI is installed. Configure provider credentials inside OpenCode as needed."
    );
    apply_provider_version_advisory(snap, "opencode", binary, version.as_deref(), settings);
}

fn configured_agent_dir(instance: &crate::provider_instances::ResolvedInstance) -> Option<&str> {
    instance
        .config
        .get("agentDir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn probed_cli_version(probe: &CliVersionProbeOutcome) -> Option<String> {
    match probe {
        CliVersionProbeOutcome::Success(result) => {
            parse_generic_cli_version_output(&format!("{}\n{}", result.stdout, result.stderr))
        }
        _ => None,
    }
}

fn apply_version_fields(snap: &mut Value, version: Option<&str>) {
    if let Some(version) = version {
        snap["version"] = json!(version);
        snap["installedVersion"] = json!(version);
    } else if let Some(object) = snap.as_object_mut() {
        object.remove("version");
        object.remove("installedVersion");
    }
}

fn apply_pi_probe_result(
    snap: &mut Value,
    probe: &CliVersionProbeOutcome,
    binary: &str,
    configured_binary: bool,
    instance: &crate::provider_instances::ResolvedInstance,
    settings: &Value,
) {
    snap["checkedAt"] = json!(iso_now());
    if matches!(probe, CliVersionProbeOutcome::Missing) {
        snap["status"] = json!("error");
        snap["available"] = json!(false);
        snap["authStatus"] = json!("unknown");
        snap["installed"] = json!(false);
        apply_version_fields(snap, None);
        snap["versionAdvisory"] = make_suppressed_provider_version_advisory(snap, None);
        snap["message"] = json!(if configured_binary {
            format!("The configured Pi CLI ({binary}) is unavailable.")
        } else {
            "Pi is not installed. Install the Pi CLI with `npm install -g @earendil-works/pi-coding-agent` or `bun install -g @earendil-works/pi-coding-agent`.".to_string()
        });
        return;
    }
    let failure = match probe {
        CliVersionProbeOutcome::Failure(error) => Some(format!(
            "Pi is installed, but the CLI health check failed: {error}."
        )),
        CliVersionProbeOutcome::Timeout => Some(
            "Pi is installed, but the CLI health check timed out before Synara could verify the installed version."
                .to_string(),
        ),
        CliVersionProbeOutcome::Nonzero(result) => {
            let detail = detail_from_command_result(result);
            Some(match detail {
                Some(detail) => format!("Pi is installed, but the CLI health check failed. {detail}"),
                None => "Pi is installed, but the CLI health check failed.".to_string(),
            })
        }
        _ => None,
    };
    if let Some(message) = failure {
        snap["status"] = json!("warning");
        snap["available"] = json!(true);
        snap["authStatus"] = json!("unknown");
        snap["installed"] = json!(true);
        apply_version_fields(snap, None);
        snap["versionAdvisory"] = make_suppressed_provider_version_advisory(snap, None);
        snap["message"] = json!(message);
        return;
    }

    let version = probed_cli_version(probe);
    snap["installed"] = json!(true);
    snap["status"] = json!("ready");
    snap["available"] = json!(true);
    snap["authStatus"] = json!("unknown");
    apply_version_fields(snap, version.as_deref());
    snap["message"] = json!(match configured_agent_dir(instance) {
        Some(agent_dir) => format!("Pi CLI is installed. Synara will use Pi agent dir {agent_dir}."),
        None => "Pi CLI is installed. Configure provider credentials inside Pi as needed.".to_string(),
    });
    apply_provider_version_advisory(snap, "pi", binary, version.as_deref(), settings);
}

fn apply_omp_probe_result(
    snap: &mut Value,
    probe: &CliVersionProbeOutcome,
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
    settings: &Value,
) {
    snap["checkedAt"] = json!(iso_now());
    let failure = match probe {
        CliVersionProbeOutcome::Missing => Some((
            "OMP CLI (`omp`) is not on PATH. Install it to use the OMP provider.".to_string(),
            true,
        )),
        CliVersionProbeOutcome::Failure(error) => Some((
            format!("OMP CLI health check failed: {error}."),
            false,
        )),
        CliVersionProbeOutcome::Timeout => Some((
            "OMP CLI health check timed out before Synara could verify the installed version.".to_string(),
            false,
        )),
        CliVersionProbeOutcome::Nonzero(result) => {
            let detail = detail_from_command_result(result);
            Some((
                match detail {
                    Some(detail) => format!("OMP CLI health check failed. {detail}"),
                    None => "OMP CLI health check failed.".to_string(),
                },
                false,
            ))
        }
        CliVersionProbeOutcome::Success(_) => None,
    };
    if let Some((message, explicit_missing)) = failure {
        snap["status"] = json!("error");
        snap["available"] = json!(false);
        snap["authStatus"] = json!("unknown");
        if explicit_missing {
            snap["installed"] = json!(false);
        } else if let Some(object) = snap.as_object_mut() {
            object.remove("installed");
        }
        apply_version_fields(snap, None);
        snap["versionAdvisory"] = make_suppressed_provider_version_advisory(snap, None);
        snap["message"] = json!(message);
        return;
    }

    let version = probed_cli_version(probe);
    snap["installed"] = json!(true);
    snap["status"] = json!("ready");
    snap["available"] = json!(true);
    snap["authStatus"] = json!("unknown");
    apply_version_fields(snap, version.as_deref());
    snap["message"] = json!(match configured_agent_dir(instance) {
        Some(agent_dir) => format!("OMP CLI is installed. Synara will use the OMP agent dir {agent_dir}."),
        None => "OMP CLI is installed. Configure provider credentials inside the OMP app as needed.".to_string(),
    });
    apply_provider_version_advisory(snap, "omp", binary, version.as_deref(), settings);
}

fn codex_probe_home_override(instance: &crate::provider_instances::ResolvedInstance) -> Option<String> {
    instance
        .config
        .get("homePath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(expand_probe_home_path)
}

fn codex_probe_command(
    binary: &str,
    args: &[&str],
    instance: &crate::provider_instances::ResolvedInstance,
) -> std::process::Command {
    let mut command = provider_probe_command(binary, args, instance, &[]);
    if let Some(home) = codex_probe_home(instance) {
        let _ = std::fs::create_dir_all(&home);
        command.env("CODEX_HOME", &home).current_dir(home);
    }
    command
}

fn probe_codex_version(
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
) -> CliVersionProbeOutcome {
    if let Some(outcome) = precheck_path_version_probe(binary) {
        return outcome;
    }
    classify_version_command(
        codex_probe_command(binary, &["--version"], instance),
        std::time::Duration::from_secs(4),
    )
}

fn probe_codex_auth_status(
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
) -> Result<Option<CliCommandResult>, String> {
    run_command_with_timeout(
        codex_probe_command(binary, &["-c", "mcp_servers={}", "login", "status"], instance),
        std::time::Duration::from_secs(4),
    )
}

fn normalize_codex_version_token(token: &str) -> Option<String> {
    let token = token.trim().trim_start_matches('v');
    let (main, prerelease) = token.split_once('-').map_or((token, None), |(main, pre)| {
        (main, Some(pre))
    });
    let mut segments = main
        .split('.')
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    if segments.len() == 2 {
        segments.push("0");
    }
    if segments.len() != 3
        || !segments
            .iter()
            .all(|segment| segment.chars().all(|ch| ch.is_ascii_digit()))
    {
        return None;
    }
    Some(match prerelease {
        Some(prerelease) if !prerelease.is_empty() => {
            format!("{}-{prerelease}", segments.join("."))
        }
        _ => segments.join("."),
    })
}

fn parse_codex_cli_version(output: &str) -> Option<String> {
    let token = parse_generic_cli_version_output(output)?;
    normalize_codex_version_token(&token)
}

fn parse_semver_for_compare(version: &str) -> Option<(u64, u64, u64, Vec<String>)> {
    let normalized = normalize_codex_version_token(version)?;
    let (main, prerelease) = normalized
        .split_once('-')
        .map_or((normalized.as_str(), None), |(main, pre)| (main, Some(pre)));
    let mut parts = main.split('.');
    Some((
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        prerelease
            .map(|pre| {
                pre.split('.')
                    .map(str::trim)
                    .filter(|segment| !segment.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
    ))
}

fn compare_prerelease_identifier(left: &str, right: &str) -> std::cmp::Ordering {
    let left_numeric = left.chars().all(|ch| ch.is_ascii_digit());
    let right_numeric = right.chars().all(|ch| ch.is_ascii_digit());
    if left_numeric && right_numeric {
        return left
            .parse::<u64>()
            .unwrap_or(0)
            .cmp(&right.parse::<u64>().unwrap_or(0));
    }
    if left_numeric {
        return std::cmp::Ordering::Less;
    }
    if right_numeric {
        return std::cmp::Ordering::Greater;
    }
    left.cmp(right)
}

fn compare_codex_versions(left: &str, right: &str) -> std::cmp::Ordering {
    let (Some(left), Some(right)) = (
        parse_semver_for_compare(left),
        parse_semver_for_compare(right),
    ) else {
        return left.cmp(right);
    };
    for index in 0..3 {
        let a = [left.0, left.1, left.2][index];
        let b = [right.0, right.1, right.2][index];
        if a != b {
            return a.cmp(&b);
        }
    }
    if left.3.is_empty() && right.3.is_empty() {
        return std::cmp::Ordering::Equal;
    }
    if left.3.is_empty() {
        return std::cmp::Ordering::Greater;
    }
    if right.3.is_empty() {
        return std::cmp::Ordering::Less;
    }
    for index in 0..left.3.len().max(right.3.len()) {
        let (Some(a), Some(b)) = (left.3.get(index), right.3.get(index)) else {
            return if left.3.get(index).is_none() {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            };
        };
        let ordering = compare_prerelease_identifier(a, b);
        if ordering != std::cmp::Ordering::Equal {
            return ordering;
        }
    }
    std::cmp::Ordering::Equal
}

fn json_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn extract_codex_auth_method(value: &Value) -> Option<String> {
    find_trimmed_string_deep(
        value,
        &["authMethod", "auth_type", "authType"],
        &["auth", "status", "session", "account"],
    )
}

struct CodexAuthParse {
    status: &'static str,
    auth_status: &'static str,
    voice_transcription_available: Option<bool>,
    message: Option<String>,
}

fn codex_plain_login_kind(output: &str) -> Option<&'static str> {
    let chatgpt = regex::Regex::new(r"(?m)^logged in using chatgpt\s*$").ok()?;
    if chatgpt.is_match(output) {
        return Some("chatgpt");
    }
    let api_key = regex::Regex::new(r"(?m)^logged in using an api key\b").ok()?;
    api_key.is_match(output).then_some("apiKey")
}

fn parse_codex_auth_status(result: &CliCommandResult) -> CodexAuthParse {
    let output = format!("{}\n{}", result.stdout, result.stderr);
    let lower = output.to_lowercase();
    if lower.contains("unknown command")
        || lower.contains("unrecognized command")
        || lower.contains("unexpected argument")
    {
        return CodexAuthParse {
            status: "warning",
            auth_status: "unknown",
            voice_transcription_available: None,
            message: Some(
                "Codex CLI authentication status command is unavailable in this Codex version."
                    .to_string(),
            ),
        };
    }
    if lower.contains("not logged in")
        || lower.contains("login required")
        || lower.contains("authentication required")
        || lower.contains("run `codex login`")
        || lower.contains("run codex login")
    {
        return CodexAuthParse {
            status: "error",
            auth_status: "unauthenticated",
            voice_transcription_available: None,
            message: Some("Codex CLI is not authenticated. Run `codex login` and try again.".to_string()),
        };
    }

    let trimmed = result.stdout.trim();
    let parsed_json = if !trimmed.is_empty() && (trimmed.starts_with('{') || trimmed.starts_with('[')) {
        serde_json::from_str::<Value>(trimmed).ok()
    } else {
        None
    };
    if let Some(json) = parsed_json.as_ref() {
        match extract_auth_boolean(json) {
            Some(true) => {
                let method = extract_codex_auth_method(json);
                return CodexAuthParse {
                    status: "ready",
                    auth_status: "authenticated",
                    voice_transcription_available: method
                        .as_deref()
                        .map(|method| method == "chatgpt" || method == "chatgptAuthTokens"),
                    message: None,
                };
            }
            Some(false) => {
                return CodexAuthParse {
                    status: "error",
                    auth_status: "unauthenticated",
                    voice_transcription_available: None,
                    message: Some(
                        "Codex CLI is not authenticated. Run `codex login` and try again.".to_string(),
                    ),
                };
            }
            None => {
                return CodexAuthParse {
                    status: "warning",
                    auth_status: "unknown",
                    voice_transcription_available: None,
                    message: Some(
                        "Could not verify Codex authentication status from JSON output (missing auth marker)."
                            .to_string(),
                    ),
                };
            }
        }
    }

    if result.code == 0 {
        let kind = codex_plain_login_kind(&lower);
        return CodexAuthParse {
            status: "ready",
            auth_status: "authenticated",
            voice_transcription_available: match kind {
                Some("chatgpt") => Some(true),
                Some("apiKey") => Some(false),
                _ => None,
            },
            message: None,
        };
    }
    let detail = detail_from_command_result(result);
    CodexAuthParse {
        status: "warning",
        auth_status: "unknown",
        voice_transcription_available: None,
        message: Some(match detail {
            Some(detail) => format!("Could not verify Codex authentication status. {detail}"),
            None => "Could not verify Codex authentication status.".to_string(),
        }),
    }
}

fn walk_codex_account_type(value: &Value) -> Option<String> {
    match value {
        Value::Array(entries) => entries.iter().find_map(walk_codex_account_type),
        Value::Object(record) => {
            if let Some(direct) = json_string(record.get("type")).or_else(|| json_string(record.get("accountType"))) {
                return Some(direct);
            }
            for key in ["account", "session", "auth"] {
                if let Some(value) = record.get(key).and_then(walk_codex_account_type) {
                    return Some(value);
                }
            }
            None
        }
        _ => None,
    }
}

fn extract_codex_account_type(result: &CliCommandResult) -> Option<&'static str> {
    let trimmed = result.stdout.trim();
    let parsed = serde_json::from_str::<Value>(trimmed).ok();
    if let Some(json) = parsed.as_ref() {
        let mut reported = Vec::new();
        if let Some(value) = walk_codex_account_type(json) {
            reported.push(value);
        }
        if let Some(value) = extract_codex_auth_method(json) {
            reported.push(value);
        }
        let normalized = reported
            .iter()
            .map(|value| {
                value
                    .to_lowercase()
                    .chars()
                    .filter(|ch: &char| !ch.is_whitespace() && *ch != '_' && *ch != '-')
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        if normalized.iter().any(|value| value == "apikey") {
            return Some("apiKey");
        }
        if normalized
            .iter()
            .any(|value| value == "chatgpt" || value == "chatgptauthtokens")
        {
            return Some("chatgpt");
        }
        return None;
    }
    let output = format!("{}\n{}", result.stdout, result.stderr).to_lowercase();
    let api_key = regex::Regex::new(r"(?m)^logged in using an api key\b").ok()?;
    if api_key.is_match(&output) {
        return Some("apiKey");
    }
    let chatgpt = regex::Regex::new(r"(?m)^logged in using chatgpt\s*$").ok()?;
    chatgpt.is_match(&output).then_some("chatgpt")
}

fn codex_account_auth_label(account_type: Option<&str>, plan_type: Option<&str>) -> Option<String> {
    if account_type == Some("apiKey") {
        return Some("OpenAI API Key".to_string());
    }
    let plan_type = plan_type?;
    Some(match plan_type {
        "free" => "ChatGPT Free Subscription".to_string(),
        "go" => "ChatGPT Go Subscription".to_string(),
        "plus" => "ChatGPT Plus Subscription".to_string(),
        "pro" => "ChatGPT Pro Subscription".to_string(),
        "team" => "ChatGPT Team Subscription".to_string(),
        "self_serve_business_usage_based" | "business" => {
            "ChatGPT Business Subscription".to_string()
        }
        "enterprise_cbp_usage_based" | "enterprise" => {
            "ChatGPT Enterprise Subscription".to_string()
        }
        "edu" => "ChatGPT Edu Subscription".to_string(),
        "unknown" => "ChatGPT Subscription".to_string(),
        other => to_title_case_words(other),
    })
}

fn codex_environment_value(instance: &crate::provider_instances::ResolvedInstance, key: &str) -> Option<String> {
    provider_instance_environment_value(instance, key)
}

fn codex_probe_home(instance: &crate::provider_instances::ResolvedInstance) -> Option<std::path::PathBuf> {
    if let Some(home) = codex_probe_home_override(instance) {
        return Some(std::path::PathBuf::from(home));
    }
    if let Some(home) = codex_environment_value(instance, "CODEX_HOME") {
        return Some(std::path::PathBuf::from(home));
    }
    codex_environment_value(instance, "HOME")
        .or_else(|| codex_environment_value(instance, "USERPROFILE"))
        .map(|home| std::path::PathBuf::from(home).join(".codex"))
        .or_else(|| {
            std::env::var("USERPROFILE")
                .ok()
                .map(|home| std::path::PathBuf::from(home).join(".codex"))
        })
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|home| std::path::PathBuf::from(home).join(".codex"))
        })
}

fn read_codex_home_file(instance: &crate::provider_instances::ResolvedInstance, name: &str) -> Option<String> {
    std::fs::read_to_string(codex_probe_home(instance)?.join(name)).ok()
}

fn parse_codex_quoted_assignment(line: &str, key: &str) -> Option<String> {
    let rest = line.strip_prefix(key)?.trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let mut chars = rest.chars();
    let quote = chars.next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let end = rest[quote.len_utf8()..].find(quote)?;
    if end == 0 {
        return None;
    }
    Some(rest[quote.len_utf8()..quote.len_utf8() + end].to_string())
}

fn parse_codex_config_model_provider(content: &str) -> Option<String> {
    let mut in_top_level = true;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            in_top_level = false;
            continue;
        }
        if in_top_level {
            if let Some(provider) = parse_codex_quoted_assignment(trimmed, "model_provider") {
                return Some(provider);
            }
        }
    }
    None
}

fn codex_file_credential_store(content: &str) -> bool {
    let mut in_top_level = true;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            in_top_level = false;
            continue;
        }
        if in_top_level {
            if let Some(mode) = parse_codex_quoted_assignment(trimmed, "cli_auth_credentials_store") {
                return mode == "file";
            }
        }
    }
    true
}

fn decode_jwt_claims(token: &str) -> Option<Value> {
    use base64::Engine as _;
    let payload = token.split('.').nth(1)?;
    let mut padded = payload.to_string();
    while padded.len() % 4 != 0 {
        padded.push('=');
    }
    let bytes = base64::engine::general_purpose::URL_SAFE.decode(padded).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn codex_auth_record_is_api_key(record: &serde_json::Map<String, Value>) -> bool {
    let mode = json_string(record.get("auth_mode")).or_else(|| json_string(record.get("authMode")));
    let api_key = json_string(record.get("OPENAI_API_KEY"))
        .or_else(|| json_string(record.get("openai_api_key")))
        .or_else(|| json_string(record.get("apiKey")));
    let has_tokens = record.get("tokens").is_some_and(Value::is_object);
    matches!(mode.as_deref(), Some("apikey") | Some("api-key"))
        || mode.as_deref().is_some_and(|mode| {
            mode.eq_ignore_ascii_case("apikey") || mode.eq_ignore_ascii_case("api-key")
        })
        || (api_key.is_some() && !has_tokens)
}

fn read_codex_account_identity(instance: &crate::provider_instances::ResolvedInstance) -> (Option<String>, Option<String>) {
    if let Some(config) = read_codex_home_file(instance, "config.toml") {
        if !codex_file_credential_store(&config) {
            return (None, None);
        }
    }
    let Some(auth) = read_codex_home_file(instance, "auth.json") else {
        return (None, None);
    };
    let Ok(auth) = serde_json::from_str::<Value>(&auth) else {
        return (None, None);
    };
    let Some(record) = auth.as_object() else {
        return (None, None);
    };
    if codex_auth_record_is_api_key(record) {
        return (None, None);
    }
    let token = record
        .get("tokens")
        .and_then(Value::as_object)
        .and_then(|tokens| {
            json_string(tokens.get("id_token")).or_else(|| json_string(tokens.get("idToken")))
        });
    let Some(claims) = token.as_deref().and_then(decode_jwt_claims) else {
        return (None, None);
    };
    let email = json_string(claims.get("email"));
    let plan = claims
        .get("https://api.openai.com/auth")
        .and_then(Value::as_object)
        .and_then(|auth| json_string(auth.get("chatgpt_plan_type")));
    (email, plan)
}

fn clear_codex_auth_projection(snap: &mut Value) {
    if let Some(object) = snap.as_object_mut() {
        object.remove("authType");
        object.remove("authLabel");
        object.remove("voiceTranscriptionAvailable");
        object.remove("accountEmail");
        object.remove("accountOrganization");
    }
}

fn apply_codex_probe_result(
    snap: &mut Value,
    probe: &CliVersionProbeOutcome,
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
    settings: &Value,
) {
    snap["checkedAt"] = json!(iso_now());
    snap["autoRuntimeModeBinaryPath"] = json!(binary);
    let failure = match probe {
        CliVersionProbeOutcome::Missing => Some((
            "Codex CLI (`codex`) is not installed or not on PATH.".to_string(),
            true,
        )),
        CliVersionProbeOutcome::Failure(error) => Some((
            format!("Failed to execute Codex CLI health check: {error}."),
            false,
        )),
        CliVersionProbeOutcome::Timeout => Some((
            "Codex CLI is installed but failed to run. Timed out while running command.".to_string(),
            false,
        )),
        CliVersionProbeOutcome::Nonzero(result) => {
            let detail = detail_from_command_result(result);
            Some((
                match detail {
                    Some(detail) => format!("Codex CLI is installed but failed to run. {detail}"),
                    None => "Codex CLI is installed but failed to run.".to_string(),
                },
                false,
            ))
        }
        CliVersionProbeOutcome::Success(_) => None,
    };
    if let Some((message, explicit_missing)) = failure {
        snap["status"] = json!("error");
        snap["available"] = json!(false);
        snap["authStatus"] = json!("unknown");
        if let Some(object) = snap.as_object_mut() {
            object.remove("version");
            object.remove("installedVersion");
            object.remove("supportsAutoRuntimeMode");
            if explicit_missing {
                object.insert("installed".to_string(), json!(false));
            } else {
                object.remove("installed");
            }
        }
        clear_codex_auth_projection(snap);
        snap["versionAdvisory"] = make_suppressed_provider_version_advisory(snap, None);
        snap["message"] = json!(message);
        return;
    }

    let output = match probe {
        CliVersionProbeOutcome::Success(result) => format!("{}\n{}", result.stdout, result.stderr),
        _ => String::new(),
    };
    let Some(version) = parse_codex_cli_version(&output) else {
        snap["status"] = json!("error");
        snap["available"] = json!(false);
        snap["authStatus"] = json!("unknown");
        if let Some(object) = snap.as_object_mut() {
            object.remove("version");
            object.remove("installedVersion");
            object.remove("supportsAutoRuntimeMode");
            object.remove("installed");
        }
        clear_codex_auth_projection(snap);
        snap["versionAdvisory"] = make_suppressed_provider_version_advisory(snap, None);
        snap["message"] = json!(
            "Codex CLI version check succeeded but returned an unrecognized version. Synara requires a verifiable v0.105.0 or newer installation; upgrade or reinstall Codex and restart Synara."
        );
        return;
    };
    snap["installed"] = json!(true);
    snap["version"] = json!(version);
    snap["installedVersion"] = json!(version);
    if compare_codex_versions(&version, "0.105.0") == std::cmp::Ordering::Less {
        snap["status"] = json!("error");
        snap["available"] = json!(false);
        snap["authStatus"] = json!("unknown");
        clear_codex_auth_projection(snap);
        if let Some(object) = snap.as_object_mut() {
            object.remove("supportsAutoRuntimeMode");
            object.remove("installed");
            object.remove("version");
            object.remove("installedVersion");
        }
        snap["versionAdvisory"] = make_suppressed_provider_version_advisory(snap, None);
        snap["message"] = json!(format!(
            "Codex CLI v{version} is too old for Synara. Upgrade to v0.105.0 or newer and restart Synara."
        ));
        return;
    }
    let supports_auto = compare_codex_versions(&version, "0.124.0") != std::cmp::Ordering::Less;
    snap["supportsAutoRuntimeMode"] = json!(supports_auto);

    let custom_provider = read_codex_home_file(instance, "config.toml")
        .as_deref()
        .and_then(parse_codex_config_model_provider)
        .is_some_and(|provider| provider != "openai");
    if custom_provider {
        snap["status"] = json!("ready");
        snap["available"] = json!(true);
        snap["authStatus"] = json!("unknown");
        clear_codex_auth_projection(snap);
        snap["message"] = json!("Using a custom Codex model provider; OpenAI login check skipped.");
        apply_provider_version_advisory(snap, "codex", binary, Some(&version), settings);
        return;
    }

    let auth_probe = probe_codex_auth_status(binary, instance);
    let auth_result = match auth_probe {
        Err(error) => {
            snap["status"] = json!("warning");
            snap["available"] = json!(true);
            snap["authStatus"] = json!("unknown");
            clear_codex_auth_projection(snap);
            snap["message"] = json!(format!("Could not verify Codex authentication status: {error}."));
            apply_provider_version_advisory(snap, "codex", binary, Some(&version), settings);
            return;
        }
        Ok(None) => {
            snap["status"] = json!("warning");
            snap["available"] = json!(true);
            snap["authStatus"] = json!("unknown");
            clear_codex_auth_projection(snap);
            snap["message"] = json!(
                "Could not verify Codex authentication status. Timed out while running command."
            );
            apply_provider_version_advisory(snap, "codex", binary, Some(&version), settings);
            return;
        }
        Ok(Some(result)) => result,
    };
    let parsed = parse_codex_auth_status(&auth_result);
    let account_type = extract_codex_account_type(&auth_result);
    let (identity_email, identity_plan) = if parsed.auth_status == "authenticated"
        && auth_result.code == 0
        && account_type == Some("chatgpt")
    {
        read_codex_account_identity(instance)
    } else {
        (None, None)
    };
    let plan_type = extract_subscription_type_from_output(&auth_result).or(identity_plan);
    snap["status"] = json!(parsed.status);
    snap["available"] = json!(true);
    snap["authStatus"] = json!(parsed.auth_status);
    if let Some(voice) = parsed.voice_transcription_available {
        snap["voiceTranscriptionAvailable"] = json!(voice);
    } else if let Some(object) = snap.as_object_mut() {
        object.remove("voiceTranscriptionAvailable");
    }
    if parsed.auth_status == "authenticated" {
        if account_type == Some("apiKey") {
            snap["authType"] = json!("apiKey");
        } else if let Some(plan_type) = plan_type.as_deref() {
            snap["authType"] = json!(plan_type);
        } else if let Some(object) = snap.as_object_mut() {
            object.remove("authType");
        }
        if let Some(label) = codex_account_auth_label(account_type, plan_type.as_deref()) {
            snap["authLabel"] = json!(label);
        } else if let Some(object) = snap.as_object_mut() {
            object.remove("authLabel");
        }
        if let Some(email) = identity_email {
            snap["accountEmail"] = json!(email);
        } else if let Some(object) = snap.as_object_mut() {
            object.remove("accountEmail");
        }
    } else if let Some(object) = snap.as_object_mut() {
        object.remove("authType");
        object.remove("authLabel");
        object.remove("accountEmail");
    }
    if let Some(message) = parsed.message {
        snap["message"] = json!(message);
    } else if let Some(object) = snap.as_object_mut() {
        object.remove("message");
    }
    apply_provider_version_advisory(snap, "codex", binary, Some(&version), settings);
}

fn parse_generic_cli_version_output(text: &str) -> Option<String> {
    let re = regex::Regex::new(r"\bv?(\d+\.\d+(?:\.\d+)?(?:-[0-9A-Za-z.-]+)?)\b").ok()?;
    let caps = re.captures(text)?;
    Some(caps.get(1)?.as_str().trim_start_matches('v').to_string())
}

fn apply_claude_auth_probe_result(
    snap: &mut Value,
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
) {
    let auth = probe_claude_auth_status(binary, instance);
    snap["status"] = json!(auth.parsed.status);
    snap["authStatus"] = json!(auth.parsed.auth_status);
    if let Some(message) = auth.parsed.message {
        snap["message"] = json!(message);
    } else if let Some(object) = snap.as_object_mut() {
        object.remove("message");
    }
    if let Some(auth_type) = auth.auth_type {
        snap["authType"] = json!(auth_type);
    } else if let Some(object) = snap.as_object_mut() {
        object.remove("authType");
    }
    if let Some(auth_label) = auth.auth_label {
        snap["authLabel"] = json!(auth_label);
    } else if let Some(object) = snap.as_object_mut() {
        object.remove("authLabel");
    }
    if let Some(email) = auth.account_email {
        snap["accountEmail"] = json!(email);
    } else if let Some(object) = snap.as_object_mut() {
        object.remove("accountEmail");
    }
    if let Some(organization) = auth.account_organization {
        snap["accountOrganization"] = json!(organization);
    } else if let Some(object) = snap.as_object_mut() {
        object.remove("accountOrganization");
    }
}

fn apply_provider_version_advisory(
    snap: &mut Value,
    provider: &str,
    binary: &str,
    version: Option<&str>,
    settings: &Value,
) {
    if settings
        .get("enableProviderUpdateChecks")
        .and_then(Value::as_bool)
        == Some(false)
    {
        snap["versionAdvisory"] = make_suppressed_provider_version_advisory(snap, None);
        return;
    }
    let Some(version) = version else {
        snap["versionAdvisory"] = make_suppressed_provider_version_advisory(snap, None);
        return;
    };
    let latest = npm_package_for(provider).and_then(npm_latest_version);
    let update_command = native_update_command(provider, binary).or_else(|| {
        npm_package_for(provider).map(|pkg| format!("npm i -g {pkg}@latest"))
    });
    let registry_is_knowable = npm_package_for(provider).is_some();
    let (status, latest_value, latest_knowable) = if let Some(latest) = latest {
        let newer = is_newer_version(version, latest.as_str());
        (
            if newer { "behind_latest" } else { "current" },
            Value::from(latest),
            true,
        )
    } else {
        ("unknown", Value::Null, registry_is_knowable)
    };
    let advisory_message = if status == "behind_latest" {
        Value::from("Install the update now or review provider settings.")
    } else {
        Value::Null
    };
    let can_update = update_command
        .as_deref()
        .is_some_and(|command| !command.trim().is_empty());
    snap["versionAdvisory"] = json!({
        "status": status,
        "currentVersion": version,
        "latestVersion": latest_value,
        "latestVersionKnowable": latest_knowable,
        "updateCommand": update_command,
        "canUpdate": can_update,
        "checkedAt": iso_now(),
        "message": advisory_message,
    });
}

fn compare_semverish(left: &str, right: &str) -> std::cmp::Ordering {
    fn parts(value: &str) -> Vec<u64> {
        value
            .trim_start_matches('v')
            .split('-')
            .next()
            .unwrap_or("")
            .split('.')
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect()
    }
    let left = parts(left);
    let right = parts(right);
    for index in 0..3 {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        if a != b {
            return a.cmp(&b);
        }
    }
    std::cmp::Ordering::Equal
}

fn claude_auto_runtime_mode_supported(version: &str) -> bool {
    compare_semverish(version, "2.1.111") != std::cmp::Ordering::Less
}

/// upstream CLI_VERSION_PATTERN: first x.y[.z][-pre] token in --version output.
fn probe_cli_version(binary: &str) -> Option<String> {
    let out = {
        #[cfg(windows)]
        if let Some(resolved) = resolve_windows_binary_path(binary) {
            use std::os::windows::process::CommandExt;
            let mut command = std::process::Command::new(resolved);
            command
                .arg("--version")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .creation_flags(0x08000000);
            run_command_with_timeout(command, std::time::Duration::from_secs(20)).ok()??
        } else {
            return None;
        }
        #[cfg(not(windows))]
        {
            run_command_with_timeout(
                shell_command(&format!("{} --version 2>/dev/null", shell_escape(binary))),
                std::time::Duration::from_secs(20),
            )
            .ok()??
        }
    };
    let text = out.stdout;
    parse_generic_cli_version_output(&text)
}

fn npm_latest_version(pkg: &str) -> Option<String> {
    // curl rather than reqwest::blocking: the refresh runs on a tokio worker,
    // where a blocking client panics on its nested runtime.
    let encoded = pkg.replace('/', "%2F");
    let url = format!("https://registry.npmjs.org/{encoded}/latest");
    let out = std::process::Command::new("curl")
        .args(["-sf", "--max-time", "8", &url])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    v.get("version").and_then(Value::as_str).map(str::to_string)
}

/// semver-ish compare: true when `latest` is strictly newer than `installed`.
fn is_newer_version(installed: &str, latest: &str) -> bool {
    fn parts(v: &str) -> Vec<u64> {
        v.trim_start_matches('v')
            .split('-')
            .next()
            .unwrap_or("")
            .split('.')
            .map(|s| s.parse::<u64>().unwrap_or(0))
            .collect()
    }
    let a = parts(installed);
    let b = parts(latest);
    for i in 0..3 {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        if y != x {
            return y > x;
        }
    }
    false
}

/// upstream providerMaintenance.ts binary names; providers probed even when no
/// snapshot exists yet (the rust port previously only re-probed existing files).
fn cli_provider_seeds() -> Vec<(&'static str, &'static str, &'static str)> {
    // (provider, displayName, default binary)
    vec![
        ("codex", "Codex", "codex"),
        ("claudeAgent", "Claude", "claude"),
        ("cursor", "Cursor", "cursor-agent"),
        ("antigravity", "Antigravity", "agy"),
        ("grok", "Grok", "grok"),
        ("droid", "Droid", "droid"),
        ("opencode", "OpenCode", "opencode"),
        ("pi", "Pi", "pi"),
        ("omp", "Oh My Pi", "omp"),
    ]
}

fn write_provider_status_file(path: &std::path::Path, snap: &Value) {
    let mut persistent = snap.clone();
    if let Some(object) = persistent.as_object_mut() {
        object.remove("updateState");
        object.remove("accountEmail");
        object.remove("accountOrganization");
    }
    let Ok(text) = serde_json::to_string_pretty(&persistent) else {
        return;
    };
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("provider-status.json");
    let temp = path.with_file_name(format!("{file_name}.tmp-{}", std::process::id()));
    if std::fs::write(&temp, format!("{text}\n")).is_err() {
        return;
    }
    if std::fs::rename(&temp, path).is_err() {
        // Windows does not replace an existing destination atomically with
        // `rename`; keep the durable write correct by falling back to
        // remove+rename when needed.
        let _ = std::fs::remove_file(path);
        let _ = std::fs::rename(&temp, path);
    }
}

fn read_exact_provider_status_cache(
    path: &std::path::Path,
    provider: &str,
    instance_id: &str,
) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    let snap = normalize_provider_status(serde_json::from_str::<Value>(&text).ok()?);
    let (driver, cached_instance) = provider_status_identity(&snap);
    if driver == provider && cached_instance == instance_id {
        Some(snap)
    } else {
        None
    }
}

fn migrate_legacy_claude_status_cache(dir: &std::path::Path) {
    let legacy = dir.join("claude.json");
    if !legacy.exists() {
        return;
    }
    let modern = dir.join("claudeAgent.json");
    if !modern.exists() {
        if let Ok(text) = std::fs::read_to_string(&legacy) {
            if let Ok(raw) = serde_json::from_str::<Value>(&text) {
                write_provider_status_file(&modern, &normalize_provider_status(raw));
            }
        }
    }
    // The legacy filename would otherwise duplicate the normalized modern row
    // forever; the canonical upstream cache key is the instance id.
    let _ = std::fs::remove_file(legacy);
}

fn clear_provider_probe_metadata(snap: &mut Value) {
    if let Some(object) = snap.as_object_mut() {
        object.remove("supportsAutoRuntimeMode");
        object.remove("autoRuntimeModeBinaryPath");
        object.remove("authType");
        object.remove("authLabel");
        object.remove("accountEmail");
        object.remove("accountOrganization");
    }
}

fn provider_probe_home_preparation_error(
    instance: &crate::provider_instances::ResolvedInstance,
) -> Option<String> {
    if !account_isolated_probe_driver(&instance.driver) {
        return None;
    }
    build_provider_probe_environment(&instance.driver, instance).err()
}

fn apply_provider_home_preparation_failure(snap: &mut Value, cause: &str) {
    snap["checkedAt"] = json!(iso_now());
    snap["status"] = json!("error");
    snap["available"] = json!(false);
    snap["authStatus"] = json!("unknown");
    snap["message"] = json!(format!(
        "Failed to prepare the private provider account home. {cause}"
    ));
    clear_provider_probe_metadata(snap);
    if let Some(object) = snap.as_object_mut() {
        for key in [
            "installed",
            "availability",
            "unavailableReason",
            "version",
            "installedVersion",
            "versionAdvisory",
            "updateState",
            "voiceTranscriptionAvailable",
        ] {
            object.remove(key);
        }
    }
}

/// Re-probe each configured provider instance and persist readiness under the
/// upstream instance-id cache filename. Callers must use `refresh_providers` so
/// overlapping RPC and settings-driven refreshes share one probe pass.
fn refresh_providers_now() -> Result<Value, WsErr> {
    let dir = std::path::PathBuf::from(state_dir()).join("provider-status");
    std::fs::create_dir_all(&dir).map_err(|e| err(format!("provider-status dir: {e}")))?;
    migrate_legacy_claude_status_cache(&dir);

    let settings = crate::server_settings::current();
    let instances = crate::provider_instances::derive_instances(&settings);
    for (provider, display, default_binary) in cli_provider_seeds() {
        for instance in instances
            .iter()
            .filter(|instance| instance.driver == provider)
        {
            let path = dir.join(format!("{}.json", instance.instance_id));
            let mut snap = read_exact_provider_status_cache(&path, provider, &instance.instance_id)
                .unwrap_or_else(|| {
                    json!({
                        "provider": provider,
                        "driver": provider,
                        "instanceId": instance.instance_id,
                        "displayName": instance.display_name,
                        "enabled": instance.enabled,
                        "installed": false,
                        "available": false,
                        "status": "warning",
                        "authStatus": "unknown",
                        "checkedAt": iso_now(),
                    })
                });
            if let Some(object) = snap.as_object_mut() {
                // Persistent status caches never carry live account identity.
                object.remove("accountEmail");
                object.remove("accountOrganization");
            }
            snap["provider"] = json!(provider);
            snap["driver"] = json!(provider);
            snap["instanceId"] = json!(instance.instance_id);
            snap["displayName"] = json!(instance.display_name);
            snap["enabled"] = json!(instance.enabled);

            if !instance.enabled {
                // Projection overlays the disabled state; do not clobber the
                // last real probe for this instance.
                continue;
            }

            let binary = instance
                .config
                .get("binaryPath")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|binary| !binary.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| default_binary.to_string());
            if provider == "codex" {
                let probe = probe_codex_version(&binary, instance);
                apply_codex_probe_result(&mut snap, &probe, &binary, instance, &settings);
                set_provider_account_identity(
                    provider,
                    &instance.instance_id,
                    snap.get("accountEmail").and_then(Value::as_str),
                    snap.get("accountOrganization").and_then(Value::as_str),
                );
                write_provider_status_file(&path, &snap);
                continue;
            }
            if provider == "cursor" {
                if let Some(cause) = provider_probe_home_preparation_error(instance) {
                    apply_provider_home_preparation_failure(&mut snap, &cause);
                    write_provider_status_file(&path, &snap);
                    continue;
                }
                let probe = probe_cursor_version(&binary, instance);
                apply_cursor_probe_result(&mut snap, &probe, &binary, instance, &settings);
                set_provider_account_identity(
                    provider,
                    &instance.instance_id,
                    snap.get("accountEmail").and_then(Value::as_str),
                    snap.get("accountOrganization").and_then(Value::as_str),
                );
                write_provider_status_file(&path, &snap);
                continue;
            }
            if provider == "grok" {
                if let Some(cause) = provider_probe_home_preparation_error(instance) {
                    apply_provider_home_preparation_failure(&mut snap, &cause);
                    write_provider_status_file(&path, &snap);
                    continue;
                }
                let probe = probe_provider_cli_version(
                    &binary,
                    instance,
                    std::time::Duration::from_secs(4),
                );
                apply_grok_probe_result(&mut snap, &probe, &binary, instance, &settings);
                set_provider_account_identity(
                    provider,
                    &instance.instance_id,
                    snap.get("accountEmail").and_then(Value::as_str),
                    snap.get("accountOrganization").and_then(Value::as_str),
                );
                write_provider_status_file(&path, &snap);
                continue;
            }
            if provider == "droid" {
                let probe = probe_droid_version(&binary, instance);
                apply_droid_probe_result(&mut snap, &probe, &binary, instance, &settings);
                set_provider_account_identity(
                    provider,
                    &instance.instance_id,
                    snap.get("accountEmail").and_then(Value::as_str),
                    snap.get("accountOrganization").and_then(Value::as_str),
                );
                write_provider_status_file(&path, &snap);
                continue;
            }
            if provider == "antigravity" {
                if let Some(cause) = provider_probe_home_preparation_error(instance) {
                    apply_provider_home_preparation_failure(&mut snap, &cause);
                    write_provider_status_file(&path, &snap);
                    continue;
                }
                let probe = probe_antigravity_version(&binary, instance);
                apply_antigravity_probe_result(&mut snap, &probe, &binary, instance, &settings);
                set_provider_account_identity(
                    provider,
                    &instance.instance_id,
                    snap.get("accountEmail").and_then(Value::as_str),
                    snap.get("accountOrganization").and_then(Value::as_str),
                );
                write_provider_status_file(&path, &snap);
                continue;
            }
            if provider == "opencode" {
                let uses_external_server = instance
                    .config
                    .get("serverUrl")
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.trim().is_empty());
                if uses_external_server {
                    apply_opencode_external_server_status(&mut snap, instance);
                } else {
                    let binary = expand_probe_home_path(&binary);
                    if let Some(cause) = provider_probe_home_preparation_error(instance) {
                        apply_provider_home_preparation_failure(&mut snap, &cause);
                        write_provider_status_file(&path, &snap);
                        continue;
                    }
                    let probe = probe_opencode_version(&binary, instance);
                    apply_opencode_probe_result(&mut snap, &probe, &binary, &settings);
                }
                set_provider_account_identity(
                    provider,
                    &instance.instance_id,
                    snap.get("accountEmail").and_then(Value::as_str),
                    snap.get("accountOrganization").and_then(Value::as_str),
                );
                write_provider_status_file(&path, &snap);
                continue;
            }
            if provider == "pi" {
                if let Some(cause) = provider_probe_home_preparation_error(instance) {
                    apply_provider_home_preparation_failure(&mut snap, &cause);
                    write_provider_status_file(&path, &snap);
                    continue;
                }
                let configured_binary = instance
                    .config
                    .get("binaryPath")
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.trim().is_empty());
                let probe = probe_provider_cli_version(
                    &binary,
                    instance,
                    std::time::Duration::from_secs(20),
                );
                apply_pi_probe_result(
                    &mut snap,
                    &probe,
                    &binary,
                    configured_binary,
                    instance,
                    &settings,
                );
                set_provider_account_identity(
                    provider,
                    &instance.instance_id,
                    snap.get("accountEmail").and_then(Value::as_str),
                    snap.get("accountOrganization").and_then(Value::as_str),
                );
                write_provider_status_file(&path, &snap);
                continue;
            }
            if provider == "omp" {
                if let Some(cause) = provider_probe_home_preparation_error(instance) {
                    apply_provider_home_preparation_failure(&mut snap, &cause);
                    write_provider_status_file(&path, &snap);
                    continue;
                }
                let probe = probe_provider_cli_version(
                    &binary,
                    instance,
                    std::time::Duration::from_secs(4),
                );
                apply_omp_probe_result(&mut snap, &probe, &binary, instance, &settings);
                set_provider_account_identity(
                    provider,
                    &instance.instance_id,
                    snap.get("accountEmail").and_then(Value::as_str),
                    snap.get("accountOrganization").and_then(Value::as_str),
                );
                write_provider_status_file(&path, &snap);
                continue;
            }
            let claude_version_probe = if provider == "claudeAgent" {
                Some(probe_claude_version(&binary, instance))
            } else {
                None
            };
            let claude_version_failure = claude_version_probe.as_ref().and_then(|probe| {
                match probe {
                    CliVersionProbeOutcome::Missing => Some((
                        "Claude Agent CLI (`claude`) is not installed or not on PATH.".to_string(),
                        true,
                    )),
                    CliVersionProbeOutcome::Failure(error) => Some((
                        format!("Failed to execute Claude Agent CLI health check: {error}."),
                        false,
                    )),
                    CliVersionProbeOutcome::Timeout => Some((
                        "Claude Agent CLI is installed but failed to run. Timed out while running command."
                            .to_string(),
                        false,
                    )),
                    CliVersionProbeOutcome::Nonzero(result) => {
                        let detail = detail_from_command_result(result);
                        Some((
                            match detail {
                                Some(detail) => format!(
                                    "Claude Agent CLI is installed but failed to run. {detail}"
                                ),
                                None => "Claude Agent CLI is installed but failed to run.".to_string(),
                            },
                            false,
                        ))
                    }
                    CliVersionProbeOutcome::Success(_) => None,
                }
            });
            let missing_binary = matches!(
                claude_version_probe.as_ref(),
                Some(CliVersionProbeOutcome::Missing)
            );
            let installed = if provider == "claudeAgent" {
                !missing_binary
            } else {
                binary_on_path(&binary)
            };
            snap["installed"] = json!(installed);
            snap["checkedAt"] = json!(iso_now());
            if provider == "claudeAgent" {
                snap["autoRuntimeModeBinaryPath"] = json!(binary);
            }
            if let Some((message, explicit_missing)) = claude_version_failure {
                snap["status"] = json!("error");
                snap["available"] = json!(false);
                snap["authStatus"] = json!("unknown");
                if let Some(object) = snap.as_object_mut() {
                    object.remove("version");
                    object.remove("installedVersion");
                    if explicit_missing {
                        object.insert("installed".to_string(), json!(false));
                    } else {
                        object.remove("installed");
                    }
                }
                clear_provider_probe_metadata(&mut snap);
                // Upstream still reports the executable selected for auto
                // runtime mode even when the health probe itself failed.
                snap["autoRuntimeModeBinaryPath"] = json!(binary);
                snap["versionAdvisory"] = make_suppressed_provider_version_advisory(&snap, None);
                snap["message"] = json!(message);
            } else if installed {
                snap["status"] = json!("ready");
                snap["available"] = json!(true);
                if let Some(object) = snap.as_object_mut() {
                    object.remove("message");
                }
                let version = if provider == "claudeAgent" {
                    match claude_version_probe.as_ref() {
                        Some(CliVersionProbeOutcome::Success(result)) => {
                            parse_generic_cli_version_output(&format!(
                                "{}\n{}",
                                result.stdout, result.stderr
                            ))
                        }
                        _ => None,
                    }
                } else {
                    probe_cli_version(&binary)
                };
                if let Some(version) = version {
                    snap["version"] = json!(version);
                    snap["installedVersion"] = snap["version"].clone();
                    if provider == "claudeAgent" {
                        snap["supportsAutoRuntimeMode"] = json!(claude_auto_runtime_mode_supported(
                            version.as_str()
                        ));
                        apply_claude_auth_probe_result(&mut snap, &binary, instance);
                    }
                    apply_provider_version_advisory(
                        &mut snap,
                        provider,
                        &binary,
                        Some(version.as_str()),
                        &settings,
                    );
                } else {
                    let successful_unparseable_claude = matches!(
                        claude_version_probe.as_ref(),
                        Some(CliVersionProbeOutcome::Success(_))
                    );
                    if provider == "claudeAgent" && successful_unparseable_claude {
                        // A zero-exit `--version` whose output has no x.y.z
                        // token is still a reachable CLI upstream: continue
                        // to the auth probe with no version and auto mode off.
                        if let Some(object) = snap.as_object_mut() {
                            object.remove("version");
                            object.remove("installedVersion");
                        }
                        snap["supportsAutoRuntimeMode"] = json!(false);
                        apply_claude_auth_probe_result(&mut snap, &binary, instance);
                        apply_provider_version_advisory(&mut snap, provider, &binary, None, &settings);
                    } else {
                        snap["version"] = Value::Null;
                        snap["installedVersion"] = Value::Null;
                        clear_provider_probe_metadata(&mut snap);
                        snap["versionAdvisory"] = make_suppressed_provider_version_advisory(&snap, None);
                    }
                }
            } else {
                snap["status"] = json!("error");
                snap["available"] = json!(false);
                snap["authStatus"] = json!("unknown");
                snap["version"] = Value::Null;
                snap["installedVersion"] = Value::Null;
                clear_provider_probe_metadata(&mut snap);
                snap["versionAdvisory"] = make_suppressed_provider_version_advisory(&snap, None);
                snap["message"] = json!(format!(
                    "{} CLI (`{}`) is not installed or not on PATH.",
                    display, binary
                ));
            }
            set_provider_account_identity(
                provider,
                &instance.instance_id,
                snap.get("accountEmail").and_then(Value::as_str),
                snap.get("accountOrganization").and_then(Value::as_str),
            );
            write_provider_status_file(&path, &snap);
        }
    }
    refresh_devin_statuses(&dir, Some(&settings))?;
    Ok(json!({"providers": provider_statuses()}))
}

struct SharedProviderRefresh {
    running: bool,
    follow_up: bool,
}

fn shared_provider_refresh_state() -> &'static (
    std::sync::Mutex<SharedProviderRefresh>,
    std::sync::Condvar,
) {
    static STATE: std::sync::OnceLock<(
        std::sync::Mutex<SharedProviderRefresh>,
        std::sync::Condvar,
    )> = std::sync::OnceLock::new();
    STATE.get_or_init(|| {
        (
            std::sync::Mutex::new(SharedProviderRefresh {
                running: false,
                follow_up: false,
            }),
            std::sync::Condvar::new(),
        )
    })
}

fn lock_shared_provider_refresh(
    mutex: &std::sync::Mutex<SharedProviderRefresh>,
) -> std::sync::MutexGuard<'_, SharedProviderRefresh> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn refresh_providers_shared(mark_follow_up: bool) -> Result<Value, WsErr> {
    let (mutex, ready) = shared_provider_refresh_state();
    let mut state = lock_shared_provider_refresh(mutex);
    if state.running {
        if mark_follow_up {
            state.follow_up = true;
        }
        while state.running {
            state = ready
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
        }
        return Ok(json!({"providers": provider_statuses()}));
    }
    state.running = true;
    state.follow_up = false;
    drop(state);

    let mut result = refresh_providers_now();
    loop {
        let mut state = lock_shared_provider_refresh(mutex);
        if result.is_ok() && state.follow_up {
            state.follow_up = false;
            drop(state);
            result = refresh_providers_now();
            continue;
        }
        state.running = false;
        ready.notify_all();
        return result;
    }
}

/// `server.refreshProviders`: join the shared provider-health probe pass.
fn refresh_providers() -> Result<Value, WsErr> {
    refresh_providers_shared(false)
}

fn settings_without_new_thread_defaults(settings: &Value) -> Value {
    let mut comparable = settings.clone();
    if let Some(object) = comparable.as_object_mut() {
        object.remove("newThreadDefaults");
    }
    comparable
}

fn settings_changed_beyond_new_thread_defaults(previous: &Value, next: &Value) -> bool {
    settings_without_new_thread_defaults(previous) != settings_without_new_thread_defaults(next)
}

/// Keep provider probes aligned with server-owned settings. Upstream shares
/// one refresh fiber and ignores composer-only default churn; this watcher
/// coalesces queued settings snapshots around the same serialized refresh.
pub(crate) fn start_settings_refresh_watch() {
    static START: std::sync::Once = std::sync::Once::new();
    START.call_once(|| {
        std::thread::spawn(|| {
            let mut rx = crate::server_settings::changes();
            let mut last = settings_without_new_thread_defaults(&crate::server_settings::current());
            loop {
                let mut latest = match rx.blocking_recv() {
                    Ok(settings) => settings,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        crate::server_settings::current()
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                };
                loop {
                    match rx.try_recv() {
                        Ok(settings) => latest = settings,
                        Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                        Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {
                            latest = crate::server_settings::current();
                        }
                        Err(tokio::sync::broadcast::error::TryRecvError::Closed) => return,
                    }
                }
                if !settings_changed_beyond_new_thread_defaults(&last, &latest) {
                    continue;
                }
                last = settings_without_new_thread_defaults(&latest);
                if let Err(error) = refresh_providers_shared(true) {
                    eprintln!("provider settings refresh failed: {}", error.0);
                }
            }
        });
    });
}

/// `server.updateProvider`: run the status snapshot's recorded update
/// command, then persist the outcome on `updateState`.
fn update_provider(payload: &Value) -> Result<Value, WsErr> {
    let provider = payload
        .get("provider")
        .and_then(|v| v.as_str())
        .map(canonical_provider_status_driver)
        .unwrap_or_default();
    if provider.is_empty() {
        return Err(WsErr("provider is required".into(), Some("VALIDATION")));
    }
    let instance = payload
        .get("instanceId")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| provider.clone());
    let path = std::path::PathBuf::from(state_dir())
        .join("provider-status")
        .join(format!("{instance}.json"));
    let text = std::fs::read_to_string(&path)
        .map_err(|_| err(format!("no provider-status snapshot for {instance}")))?;
    let mut snap: Value = serde_json::from_str(&text).map_err(|e| err(e.to_string()))?;
    let cmd = snap
        .pointer("/versionAdvisory/updateCommand")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let Some(cmd) = cmd else {
        return Err(WsErr(
            format!("no update command available for {instance}"),
            Some("ServerProviderUpdateError"),
        ));
    };
    let started = iso_now();
    let out = shell_command(&cmd).output();
    let (status, output) = match out {
        Ok(o) => (
            if o.status.success() {
                "succeeded"
            } else {
                "failed"
            },
            String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr),
        ),
        Err(e) => ("failed", e.to_string()),
    };
    snap["updateState"] = json!({
        "status": status,
        "startedAt": started,
        "finishedAt": iso_now(),
        "message": Value::Null,
        "output": output.chars().take(10_000).collect::<String>(),
    });
    // upstream: a successful update invalidates the version advisory, so
    // re-probe the binary and recompute rather than leaving the stale
    // pre-update installedVersion in place.
    if status == "succeeded" {
        let settings = crate::server_settings::current();
        let resolved_instance = crate::provider_instances::resolve_instance(
            &settings,
            Some(&instance),
            Some(&provider),
        );
        let default_binary = cli_provider_seeds()
            .iter()
            .find(|(p, _, _)| *p == provider)
            .map(|(_, _, b)| b.to_string());
        let binary = resolved_instance
            .as_ref()
            .and_then(|resolved| resolved.config.get("binaryPath"))
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string)
            .or(default_binary);
        if let Some(binary) = binary {
            if let Some(version) = probe_cli_version(&binary) {
                snap["version"] = json!(version);
                snap["installedVersion"] = snap["version"].clone();
                if let Some(latest) = snap
                    .pointer("/versionAdvisory/latestVersion")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                {
                    let installed = snap["version"].as_str().unwrap_or_default().to_string();
                    snap["versionAdvisory"]["status"] = json!(if is_newer_version(&installed, &latest) {
                        "behind_latest"
                    } else {
                        "current"
                    });
                    snap["versionAdvisory"]["currentVersion"] = json!(installed);
                    if let Some(object) = snap["versionAdvisory"].as_object_mut() {
                        object.remove("updateAvailable");
                    }
                }
            }
        }
    }
    set_provider_update_state(&provider, &instance, snap["updateState"].clone());
    write_provider_status_file(&path, &snap);
    Ok(json!({"providers": provider_statuses()}))
}

pub(crate) fn binary_on_path(binary: &str) -> bool {
    crate::process_command::executable_on_path(binary)
}

/// Whether the CLI backing a provider is visible on this host, honoring the
/// same per-provider binaryPath setting used by refreshProviders.
pub(crate) fn provider_cli_installed(provider: &str, default_binary: &str) -> bool {
    let settings = crate::server_settings::current();
    let binary = Some(&settings)
        .and_then(|value| value.pointer(&format!("/providers/{provider}/binaryPath")))
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(default_binary);
    binary_on_path(binary)
}


fn iso_now() -> String {
    // RFC3339 UTC seconds.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = secs / 86400;
    let t = secs % 86400;
    let (y, m, d) = civil_from_days(days as i64);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        t / 3600,
        (t % 3600) / 60,
        t % 60
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_model_cache_key_uses_upstream_field_order_and_instance_options() {
        let claude = crate::provider_instances::ResolvedInstance {
            instance_id: "claude-work".to_string(),
            driver: "claudeAgent".to_string(),
            display_name: "Claude Work".to_string(),
            enabled: true,
            is_default: false,
            config: json!({
                "binaryPath": "claude-alt",
                "homePath": "D:/claude-home",
                "environment": [{"name":"CLAUDE_TOKEN","value":"secret"}]
            }),
            environment: vec![("CLAUDE_TOKEN".to_string(), "secret".to_string())],
            has_environment: true,
        };
        let payload = json!({
            "provider": "claudeAgent",
            "instanceId": "claude-work",
            "cwd": "D:/repo",
            "binaryPath": "payload-ignored",
            "apiEndpoint": "payload-endpoint-survives"
        });
        let key = provider_model_cache_key(&payload, &claude);
        let fields: Vec<Value> = serde_json::from_str(&key).unwrap();
        assert_eq!(fields.len(), 14, "Claude always carries the runtimeVersion slot");
        assert_eq!(fields[0], json!("claudeAgent"));
        assert_eq!(fields[1], json!("claude-work"));
        assert_eq!(fields[2], json!("claude-alt"));
        assert_eq!(fields[3], json!("D:/claude-home"));
        assert_eq!(
            fields[6],
            json!("payload-endpoint-survives"),
            "instance replacement only deletes the provider-specific key set"
        );
        assert_eq!(fields[12], json!("D:/repo"));
        let environment_key: Vec<Vec<Value>> = serde_json::from_str(
            fields[11].as_str().expect("environment key is serialized"),
        )
        .unwrap();
        assert_eq!(environment_key[0][0], json!("CLAUDE_TOKEN"));
        assert_eq!(environment_key[0][1], json!(hash_cache_component("secret")));

        let opencode = crate::provider_instances::ResolvedInstance {
            instance_id: "opencode".to_string(),
            driver: "opencode".to_string(),
            display_name: "OpenCode".to_string(),
            enabled: true,
            is_default: true,
            config: json!({
                "serverUrl": "http://127.0.0.1:4096",
                "serverPassword": "secret",
                "experimentalWebSockets": true
            }),
            environment: Vec::new(),
            has_environment: false,
        };
        let payload = json!({"provider":"opencode","instanceId":"opencode","cwd":"D:/repo"});
        let fields: Vec<Value> = serde_json::from_str(&provider_model_cache_key(&payload, &opencode)).unwrap();
        assert_eq!(fields.len(), 14, "OpenCode always carries the config fingerprint slot");
        assert_eq!(fields[8], json!("http://127.0.0.1:4096"));
        assert_eq!(fields[9], json!(hash_cache_component("secret")));
        assert_eq!(fields[10], json!(true));
        assert!(fields[13].is_string() || fields[13].is_null());
    }

    fn resolved_instance_for_cache_test(
        instance_id: &str,
        driver: &str,
        is_default: bool,
        config: Value,
        environment: Vec<(String, String)>,
        has_environment: bool,
    ) -> crate::provider_instances::ResolvedInstance {
        crate::provider_instances::ResolvedInstance {
            instance_id: instance_id.to_string(),
            driver: driver.to_string(),
            display_name: instance_id.to_string(),
            enabled: true,
            is_default,
            config,
            environment,
            has_environment,
        }
    }

    #[test]
    fn claude_model_cache_key_tracks_config_directory_environment() {
        let payload = json!({
            "provider": "claudeAgent",
            "instanceId": "claude-work",
            "cwd": "D:/repo",
        });
        let instance_a = resolved_instance_for_cache_test(
            "claude-work",
            "claudeAgent",
            false,
            json!({"configDir": "D:/claude-a"}),
            Vec::new(),
            false,
        );
        let key_a = provider_model_cache_key(&payload, &instance_a);
        let fields_a: Vec<Value> = serde_json::from_str(&key_a).unwrap();
        let environment_a: Vec<Vec<Value>> =
            serde_json::from_str(fields_a[11].as_str().expect("config dir environment is keyed"))
                .unwrap();
        assert_eq!(
            environment_a,
            vec![vec![
                json!("CLAUDE_CONFIG_DIR"),
                json!(hash_cache_component("D:/claude-a"))
            ]]
        );

        let instance_b = resolved_instance_for_cache_test(
            "claude-work",
            "claudeAgent",
            false,
            json!({"configDir": "D:/claude-b"}),
            Vec::new(),
            false,
        );
        assert_ne!(key_a, provider_model_cache_key(&payload, &instance_b));

        let instance_secure = resolved_instance_for_cache_test(
            "claude-work",
            "claudeAgent",
            false,
            json!({"secureStorageDir": "D:/claude-secure"}),
            Vec::new(),
            false,
        );
        let key_secure = provider_model_cache_key(&payload, &instance_secure);
        let fields_secure: Vec<Value> = serde_json::from_str(&key_secure).unwrap();
        let environment_secure: Vec<Vec<Value>> = serde_json::from_str(
            fields_secure[11]
                .as_str()
                .expect("secure storage environment is keyed"),
        )
        .unwrap();
        assert_eq!(
            environment_secure,
            vec![vec![
                json!("CLAUDE_SECURESTORAGE_CONFIG_DIR"),
                json!(hash_cache_component("D:/claude-secure"))
            ]]
        );

        let payload_with_environment = json!({
            "provider": "claudeAgent",
            "instanceId": "claude-work",
            "cwd": "D:/repo",
            "environment": {"IGNORED": "payload"},
        });
        assert_eq!(
            key_a,
            provider_model_cache_key(&payload_with_environment, &instance_a),
            "instance config environment replaces the payload environment"
        );
    }

    #[test]
    fn omp_model_cache_key_matches_upstream_account_scope() {
        let default_instance = resolved_instance_for_cache_test(
            "omp",
            "omp",
            true,
            json!({}),
            Vec::new(),
            false,
        );
        let key = omp_model_cache_key(
            &json!({"provider": "omp", "cwd": "/repo/a"}),
            &default_instance,
        );
        assert_eq!(key, "omp\0\0");
        assert_eq!(
            key,
            omp_model_cache_key(
                &json!({"provider": "omp", "cwd": "/repo/b"}),
                &default_instance
            ),
            "OMP catalog reuse ignores cwd like upstream"
        );
        assert_eq!(
            omp_model_cache_key(
                &json!({"provider": "omp", "cwd": "/repo/a", "binaryPath": "omp-alt"}),
                &default_instance
            ),
            "omp-alt\0\0"
        );

        let with_agent_dir = resolved_instance_for_cache_test(
            "omp",
            "omp",
            true,
            json!({"agentDir": "/agent-work"}),
            Vec::new(),
            false,
        );
        assert_eq!(
            omp_model_cache_key(
                &json!({"provider": "omp", "cwd": "/repo/a"}),
                &with_agent_dir
            ),
            "omp\0/agent-work\0"
        );

        let with_environment = resolved_instance_for_cache_test(
            "omp",
            "omp",
            true,
            json!({}),
            vec![
                ("B".to_string(), "two".to_string()),
                ("A".to_string(), "one".to_string()),
                ("CLAUDE_CONFIG_DIR".to_string(), "x".to_string()),
            ],
            true,
        );
        assert_eq!(
            omp_model_cache_key(
                &json!({"provider": "omp", "cwd": "/repo/a"}),
                &with_environment
            ),
            format!(
                "omp\0\0{}",
                "a38a40b7578d4b47e05cca7808d73d83fd428d431374ac794566c0d5df7e337e"
            )
        );

        let changed_value = resolved_instance_for_cache_test(
            "omp",
            "omp",
            true,
            json!({}),
            vec![
                ("B".to_string(), "changed".to_string()),
                ("A".to_string(), "one".to_string()),
                ("CLAUDE_CONFIG_DIR".to_string(), "x".to_string()),
            ],
            true,
        );
        assert_ne!(
            omp_model_cache_key(
                &json!({"provider": "omp", "cwd": "/repo/a"}),
                &with_environment
            ),
            omp_model_cache_key(
                &json!({"provider": "omp", "cwd": "/repo/a"}),
                &changed_value
            )
        );

        let nondefault_instance = resolved_instance_for_cache_test(
            "omp_work",
            "omp",
            false,
            json!({}),
            Vec::new(),
            false,
        );
        assert_eq!(
            omp_model_cache_key(
                &json!({"provider": "omp", "cwd": "/repo/a"}),
                &nondefault_instance
            ),
            format!(
                "omp\0\0{}",
                "1dc5d33608885f3f7d7d88285db5d6ea60ab41e485f58190fce047bcbf04c0db"
            )
        );

        let payload_environment = json!({
            "provider": "omp",
            "cwd": "/repo/a",
            "environment": {"A": "one"},
        });
        assert_eq!(
            omp_model_cache_key(&payload_environment, &default_instance),
            format!(
                "omp\0\0{}",
                "00770768faf735dc99854e12001b52cfb8adb31607ae00a5f49af13dbf7146d3"
            )
        );
        let explicit_instance_payload = json!({
            "provider": "omp",
            "instanceId": "omp",
            "cwd": "/repo/a",
            "environment": {"A": "one"},
        });
        assert_eq!(
            omp_model_cache_key(&explicit_instance_payload, &default_instance),
            "omp\0\0",
            "explicit instance selection drops the payload environment before account scoping"
        );
    }

    #[test]
    fn omp_discovery_cache_caps_and_refreshes_insertion_order() {
        let mut cache = OmpDiscoveryCache::default();
        let now = 1_000;
        for index in 0..OMP_DISCOVERY_CACHE_MAX_ENTRIES {
            cache.set(
                &format!("key-{index}"),
                json!({"index": index}),
                now,
                DISCOVERY_CACHE_TTL_MS,
            );
        }
        assert_eq!(cache.entries.len(), OMP_DISCOVERY_CACHE_MAX_ENTRIES);

        cache.set(
            "key-0",
            json!({"index": 100}),
            now,
            DISCOVERY_CACHE_TTL_MS,
        );
        assert_eq!(cache.entries.len(), OMP_DISCOVERY_CACHE_MAX_ENTRIES);
        assert_eq!(
            cache.entries.last().map(|(key, _)| key.as_str()),
            Some("key-0"),
            "rewriting an existing key moves it to the newest insertion position"
        );

        cache.set("key-16", json!({"index": 16}), now, DISCOVERY_CACHE_TTL_MS);
        assert_eq!(cache.entries.len(), OMP_DISCOVERY_CACHE_MAX_ENTRIES);
        assert_eq!(
            cache.get("key-1", false, now),
            None,
            "overflow evicts the oldest insertion"
        );
        assert_eq!(cache.get("key-0", false, now).unwrap()["index"], json!(100));
        assert_eq!(cache.get("key-16", false, now).unwrap()["index"], json!(16));
        let hit = cache.get("key-0", false, now).unwrap();
        assert_eq!(hit["cached"], json!(true));
        assert_eq!(
            cache
                .entries
                .iter()
                .find(|(key, _)| key == "key-0")
                .unwrap()
                .1
                .1
                .get("cached"),
            None,
            "cache hits do not mutate the stored result"
        );

        assert!(!cache.delete("key-missing"));
        assert!(cache.delete("key-2"));
        assert_eq!(cache.entries.len(), OMP_DISCOVERY_CACHE_MAX_ENTRIES - 1);
        assert!(cache.get("key-2", false, now).is_none());
    }

    #[test]
    fn omp_discovery_cache_expires_after_five_minutes_and_honors_force_reload() {
        let mut cache = OmpDiscoveryCache::default();
        let now = 10_000;
        cache.set(
            "omp-key",
            json!({"models": [{"slug": "m"}]}),
            now,
            DISCOVERY_CACHE_TTL_MS,
        );
        assert_eq!(DISCOVERY_CACHE_TTL_MS, 5 * 60_000);
        assert!(cache
            .get("omp-key", false, now + DISCOVERY_CACHE_TTL_MS - 1)
            .is_some());
        assert!(cache
            .get("omp-key", false, now + DISCOVERY_CACHE_TTL_MS)
            .is_none());
        assert!(
            cache.get("omp-key", true, now).is_none(),
            "forceReload bypasses a fresh entry"
        );
    }

    #[test]
    fn omp_command_cache_key_matches_upstream_layout_and_isolation() {
        let default_instance = resolved_instance_for_cache_test(
            "omp",
            "omp",
            true,
            json!({}),
            Vec::new(),
            false,
        );
        let payload = json!({"provider": "omp", "cwd": "/repo/a"});
        let input = discovery_key_input(&payload, &default_instance);
        assert_eq!(omp_command_cache_key(&input, "omp"), "omp\0\0/repo/a\0");
        assert_eq!(
            omp_model_cache_key(&payload, &default_instance),
            "omp\0\0",
            "model cache key has no cwd component"
        );

        let other_cwd = json!({"provider": "omp", "cwd": "/repo/b"});
        assert_ne!(
            omp_command_cache_key(&discovery_key_input(&other_cwd, &default_instance), "omp"),
            omp_command_cache_key(&input, "omp"),
            "command cache misses when cwd changes"
        );
        assert_eq!(
            omp_model_cache_key(&other_cwd, &default_instance),
            omp_model_cache_key(&payload, &default_instance),
            "model cache ignores cwd"
        );

        let custom_binary = json!({
            "provider": "omp",
            "cwd": "/repo/a",
            "binaryPath": "omp-alt",
        });
        assert_eq!(
            omp_command_cache_key(
                &discovery_key_input(&custom_binary, &default_instance),
                "omp"
            ),
            "omp-alt\0\0/repo/a\0"
        );
        assert_eq!(
            omp_model_cache_key(&custom_binary, &default_instance),
            "omp-alt\0\0"
        );

        let with_agent_dir = resolved_instance_for_cache_test(
            "omp",
            "omp",
            true,
            json!({"agentDir": "/agent-work"}),
            Vec::new(),
            false,
        );
        assert_eq!(
            omp_command_cache_key(
                &discovery_key_input(&payload, &with_agent_dir),
                "omp"
            ),
            "omp\0/agent-work\0/repo/a\0"
        );
        assert_eq!(
            omp_model_cache_key(&payload, &with_agent_dir),
            "omp\0/agent-work\0"
        );
        let payload_agent_dir = json!({
            "provider": "omp",
            "cwd": "/repo/a",
            "agentDir": "/payload-agent",
        });
        assert_eq!(
            omp_command_cache_key(
                &discovery_key_input(&payload_agent_dir, &default_instance),
                "omp"
            ),
            "omp\0/payload-agent\0/repo/a\0"
        );

        let env_one = json!({
            "provider": "omp",
            "cwd": "/repo/a",
            "environment": {"A": "one"},
        });
        let env_two = json!({
            "provider": "omp",
            "cwd": "/repo/a",
            "environment": {"A": "two"},
        });
        let env_one_key = omp_command_cache_key(
            &discovery_key_input(&env_one, &default_instance),
            "omp",
        );
        assert_eq!(
            env_one_key,
            format!(
                "omp\0\0/repo/a\0{}",
                "00770768faf735dc99854e12001b52cfb8adb31607ae00a5f49af13dbf7146d3"
            )
        );
        assert_ne!(
            env_one_key,
            omp_command_cache_key(&discovery_key_input(&env_two, &default_instance), "omp"),
            "environment changes miss the command cache"
        );

        let nondefault_instance = resolved_instance_for_cache_test(
            "omp_work",
            "omp",
            false,
            json!({}),
            Vec::new(),
            false,
        );
        let nondefault_key = omp_command_cache_key(
            &discovery_key_input(&payload, &nondefault_instance),
            "omp_work",
        );
        assert_eq!(
            nondefault_key,
            format!(
                "omp\0\0/repo/a\0{}",
                "1dc5d33608885f3f7d7d88285db5d6ea60ab41e485f58190fce047bcbf04c0db"
            )
        );
    }

    #[test]
    fn omp_command_discovery_does_not_cache_empty_and_marks_hits() {
        let cache = std::sync::Mutex::new(OmpDiscoveryCache::default());
        let instance = resolved_instance_for_cache_test(
            "omp",
            "omp",
            true,
            json!({}),
            Vec::new(),
            false,
        );
        let unique = crate::orchestration_engine::uuid_v4();
        let cwd = std::env::temp_dir()
            .join(format!("rune-omp-command-{unique}"))
            .to_string_lossy()
            .to_string();
        let binary = format!("omp-{unique}");
        let payload = json!({
            "provider": "omp",
            "cwd": cwd,
            "binaryPath": format!("  {binary}  "),
            "agentDir": "  /agent-work  ",
        });

        let empty_calls = std::sync::atomic::AtomicUsize::new(0);
        let expected_cwd = std::env::temp_dir()
            .join(format!("rune-omp-command-{unique}"))
            .to_string_lossy()
            .to_string();
        let first = omp_command_discovery_result_with_cache(
            &cache,
            &payload,
            &instance,
            |cwd, protocol_cwd, binary, agent_dir| {
                assert_eq!(cwd, expected_cwd);
                assert_eq!(protocol_cwd, expected_cwd);
                assert_eq!(binary, format!("omp-{unique}"));
                assert_eq!(agent_dir, Some("/agent-work"));
                empty_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(Vec::new())
            },
        )
        .unwrap();
        assert_eq!(first["commands"], json!([]));
        assert_eq!(first["source"], json!("omp-acp"));
        assert_eq!(first["cached"], json!(false));

        let second =
            omp_command_discovery_result_with_cache(&cache, &payload, &instance, |_, _, _, _| {
                empty_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(Vec::new())
            })
            .unwrap();
        assert_eq!(second["cached"], json!(false));
        assert_eq!(
            empty_calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "empty command lists are never cached"
        );

        let nonempty_calls = std::sync::atomic::AtomicUsize::new(0);
        let discovered = vec![json!({"name": "help", "description": "Show help"})];
        let first = omp_command_discovery_result_with_cache(&cache, &payload, &instance, |_, _, _, _| {
            nonempty_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(discovered.clone())
        })
        .unwrap();
        assert_eq!(first["cached"], json!(false));
        assert_eq!(first["commands"], json!(discovered));

        let hit = omp_command_discovery_result_with_cache(&cache, &payload, &instance, |_, _, _, _| {
            panic!("cache hit must not run discovery");
        })
        .unwrap();
        assert_eq!(hit["cached"], json!(true));
        assert_eq!(hit["commands"], json!(discovered));
        assert_eq!(nonempty_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        let mut forced_payload = payload.clone();
        forced_payload["forceReload"] = json!(true);
        let forced =
            omp_command_discovery_result_with_cache(&cache, &forced_payload, &instance, |_, _, _, _| {
                nonempty_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(discovered.clone())
            })
            .unwrap();
        assert_eq!(forced["cached"], json!(false));
        assert_eq!(nonempty_calls.load(std::sync::atomic::Ordering::SeqCst), 2);

        let mut env_payload = payload.clone();
        env_payload["environment"] = json!({"OMP_ACCOUNT": "other"});
        let env_first =
            omp_command_discovery_result_with_cache(&cache, &env_payload, &instance, |_, _, _, _| {
                Ok(discovered.clone())
            })
            .unwrap();
        assert_eq!(
            env_first["cached"],
            json!(false),
            "environment changes miss the command cache"
        );

        let mut other_cwd = payload.clone();
        other_cwd["cwd"] = json!(
            std::env::temp_dir()
                .join(format!("rune-omp-command-{unique}-other"))
                .to_string_lossy()
                .to_string()
        );
        let cwd_first =
            omp_command_discovery_result_with_cache(&cache, &other_cwd, &instance, |_, _, _, _| {
                Ok(discovered.clone())
            })
            .unwrap();
        assert_eq!(
            cwd_first["cached"],
            json!(false),
            "cwd changes miss the command cache"
        );
    }

    #[test]
    fn omp_model_discovery_cache_hits_bypass_lock_and_ignore_force_reload() {
        let cache = std::sync::Mutex::new(OmpDiscoveryCache::default());
        let instance = resolved_instance_for_cache_test(
            "omp",
            "omp",
            true,
            json!({}),
            Vec::new(),
            false,
        );
        let unique = crate::orchestration_engine::uuid_v4();
        let payload = json!({
            "provider": "omp",
            "binaryPath": format!("  omp-model-{unique}  "),
            "agentDir": "  /model-agent  ",
        });
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let first =
            omp_model_discovery_result_with_cache(&cache, &payload, &instance, |binary, agent_dir| {
                assert_eq!(binary, format!("omp-model-{unique}"));
                assert_eq!(agent_dir, Some("/model-agent"));
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(json!({"models": [{"slug": "m"}], "source": "omp-cli", "cached": false}))
            })
            .unwrap();
        assert_eq!(first["cached"], json!(false));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        let hit =
            omp_model_discovery_result_with_cache(&cache, &payload, &instance, |_, _| {
                panic!("model cache hit must not run discovery");
            })
            .unwrap();
        assert_eq!(hit["cached"], json!(true));
        assert_eq!(hit["models"], json!([{"slug": "m"}]));

        let mut forced = payload.clone();
        forced["forceReload"] = json!(true);
        let forced_hit =
            omp_model_discovery_result_with_cache(&cache, &forced, &instance, |_, _| {
                panic!("OMP model discovery has no adapter-level forceReload bypass");
            })
            .unwrap();
        assert_eq!(forced_hit["cached"], json!(true));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn omp_discovery_lock_serializes_distinct_misses() {
        let instance = std::sync::Arc::new(resolved_instance_for_cache_test(
            "omp",
            "omp",
            true,
            json!({}),
            Vec::new(),
            false,
        ));
        let active = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_active = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let unique = crate::orchestration_engine::uuid_v4();
        let handles = ["first", "second"].map(|key| {
            let instance = instance.clone();
            let active = active.clone();
            let max_active = max_active.clone();
            let order = order.clone();
            let unique = unique.clone();
            std::thread::spawn(move || {
                let cache = std::sync::Mutex::new(OmpDiscoveryCache::default());
                let payload = json!({
                    "provider": "omp",
                    "binaryPath": format!("omp-lock-{unique}-{key}"),
                });
                omp_model_discovery_result_with_cache(
                    &cache,
                    &payload,
                    instance.as_ref(),
                    |_, _| {
                        let running = active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                        max_active.fetch_max(running, std::sync::atomic::Ordering::SeqCst);
                        order.lock().unwrap().push(format!("start-{key}"));
                        std::thread::sleep(std::time::Duration::from_millis(40));
                        order.lock().unwrap().push(format!("end-{key}"));
                        active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                        Ok(json!({"models": [{"slug": key}], "source": "test", "cached": false}))
                    },
                )
                .unwrap();
            })
        });
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(
            max_active.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "distinct OMP discovery misses never overlap under the shared lock"
        );
        let order = order.lock().unwrap();
        assert_eq!(order.len(), 4);
        assert!(order[1].starts_with("end-"));
        assert_eq!(
            order[0].strip_prefix("start-"),
            order[1].strip_prefix("end-"),
            "the second miss starts only after the first discovery finishes"
        );
    }

    #[test]
    fn omp_discovery_lock_reuses_concurrent_duplicate_miss() {
        let instance = std::sync::Arc::new(resolved_instance_for_cache_test(
            "omp",
            "omp",
            true,
            json!({}),
            Vec::new(),
            false,
        ));
        let cache = std::sync::Arc::new(std::sync::Mutex::new(OmpDiscoveryCache::default()));
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let unique = crate::orchestration_engine::uuid_v4();
        let payload = json!({
            "provider": "omp",
            "binaryPath": format!("omp-duplicate-{unique}"),
        });
        let handles = (0..2)
            .map(|_| {
                let instance = instance.clone();
                let cache = cache.clone();
                let calls = calls.clone();
                let payload = payload.clone();
                std::thread::spawn(move || {
                    omp_model_discovery_result_with_cache(
                        cache.as_ref(),
                        &payload,
                        instance.as_ref(),
                        |_, _| {
                            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            std::thread::sleep(std::time::Duration::from_millis(30));
                            Ok(json!({"models": [{"slug": "m"}], "source": "test", "cached": false}))
                        },
                    )
                    .unwrap()
                })
            })
            .collect::<Vec<_>>();
        let results = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a duplicate miss reuses the result written while it waited for the lock"
        );
        assert_eq!(
            results.iter().filter(|result| result["cached"] == json!(true)).count(),
            1
        );
    }

    #[test]
    fn omp_command_discovery_timeout_error_releases_shared_lock() {
        let instance = resolved_instance_for_cache_test(
            "omp",
            "omp",
            true,
            json!({}),
            Vec::new(),
            false,
        );
        let unique = crate::orchestration_engine::uuid_v4();
        let payload = json!({
            "provider": "omp",
            "cwd": std::env::temp_dir()
                .join(format!("rune-omp-command-timeout-{unique}"))
                .to_string_lossy()
                .to_string(),
            "binaryPath": format!("omp-command-timeout-{unique}"),
        });
        let cache = std::sync::Mutex::new(OmpDiscoveryCache::default());
        let error = omp_command_discovery_result_with_cache(
            &cache,
            &payload,
            &instance,
            |_, _, _, _| Err(err("Timed out while discovering Omp commands over ACP.")),
        )
        .expect_err("timeout must surface");
        assert_eq!(error.0, "Timed out while discovering Omp commands over ACP.");

        let cache = std::sync::Arc::new(std::sync::Mutex::new(OmpDiscoveryCache::default()));
        let instance = std::sync::Arc::new(instance);
        let (tx, rx) = std::sync::mpsc::channel();
        let payload = payload.clone();
        std::thread::spawn(move || {
            let result = omp_command_discovery_result_with_cache(
                cache.as_ref(),
                &payload,
                instance.as_ref(),
                |_, _, _, _| Ok(vec![json!({"name": "help", "description": "Show help"})]),
            );
            let _ = tx.send(result);
        });
        let result = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("shared OMP discovery lock must be released after a timeout error");
        let result = result.unwrap();
        assert_eq!(
            result["commands"],
            json!([{"name": "help", "description": "Show help"}])
        );
    }

    #[test]
    fn resolve_acp_session_cwd_prefers_input_then_session_then_server_then_home() {
        let root = std::env::temp_dir();
        let explicit = root.join("rune-explicit-cwd").to_string_lossy().to_string();
        let session = root.join("rune-session-cwd").to_string_lossy().to_string();
        let server = root.join("rune-server-cwd").to_string_lossy().to_string();
        let home = root.join("rune-home-cwd").to_string_lossy().to_string();
        assert_eq!(
            resolve_acp_session_cwd(
                Some(&format!("  {explicit}  ")),
                Some(&session),
                Some(&server),
                Some(&home)
            ),
            Some(explicit)
        );
        assert_eq!(
            resolve_acp_session_cwd(Some("   "), Some(&session), Some(&server), Some(&home)),
            Some(session),
            "blank input cwd falls through to the session cwd"
        );
        assert_eq!(
            resolve_acp_session_cwd(None, None, Some(&server), Some(&home)),
            Some(server)
        );
        assert_eq!(
            resolve_acp_session_cwd(None, None, Some("  "), Some(&home)),
            Some(home),
            "blank server cwd falls through to the home directory"
        );
        assert_eq!(
            resolve_acp_session_cwd(None, None, Some("  "), Some("  ")),
            None,
            "no cwd and no fallback must reject discovery"
        );
    }

    #[cfg(windows)]
    #[test]
    fn resolve_acp_session_cwd_normalizes_windows_wsl_unc_paths() {
        assert_eq!(
            resolve_acp_session_cwd(
                Some(r"\\wsl.localhost\Ubuntu-24.04\home\dev\synara"),
                None,
                None,
                None
            ),
            Some("/home/dev/synara".to_string())
        );
        assert_eq!(
            resolve_acp_session_cwd(Some(r"\\wsl$\Debian\home\dev\repo"), None, None, None),
            Some("/home/dev/repo".to_string())
        );
        assert_eq!(
            resolve_acp_session_cwd(Some(r"C:\src\synara"), None, None, None),
            Some(r"C:\src\synara".to_string()),
            "ordinary Windows workspaces pass through unchanged"
        );
        let (spawn_cwd, protocol_cwd) = omp_command_discovery_cwds(&json!({
            "cwd": r"\\wsl$\Debian\home\dev\repo"
        }))
        .unwrap();
        assert_eq!(
            spawn_cwd, r"\\wsl$\Debian\home\dev\repo",
            "the child keeps launching in the Windows UNC workspace"
        );
        assert_eq!(
            protocol_cwd, "/home/dev/repo",
            "only the ACP session cwd is translated for WSL"
        );
    }

    #[test]
    fn omp_discovery_input_precedence_trims_binary_and_agent_dir() {
        let instance = resolved_instance_for_cache_test(
            "omp",
            "omp",
            true,
            json!({"binaryPath": "  omp-instance  ", "agentDir": "  /instance-agent  "}),
            Vec::new(),
            false,
        );
        let payload = json!({
            "provider": "omp",
            "binaryPath": "  omp-payload  ",
            "agentDir": "  /payload-agent  ",
        });
        let input = discovery_key_input(&payload, &instance);
        assert_eq!(
            omp_discovery_binary(&input),
            "omp-instance",
            "instance config overrides the payload and trims whitespace"
        );
        assert_eq!(input.agent_dir.as_deref(), Some("/instance-agent"));
        assert_eq!(
            omp_model_cache_key_from_input(&input, "omp"),
            "omp-instance\0/instance-agent\0"
        );

        let default_instance = resolved_instance_for_cache_test(
            "omp",
            "omp",
            true,
            json!({"binaryPath": "omp", "agentDir": "   "}),
            Vec::new(),
            false,
        );
        let unset_payload = json!({
            "provider": "omp",
            "binaryPath": "   ",
            "agentDir": "   ",
        });
        let input = discovery_key_input(&unset_payload, &default_instance);
        assert_eq!(omp_discovery_binary(&input), "omp");
        assert_eq!(input.agent_dir, None);
        assert_eq!(omp_model_cache_key_from_input(&input, "omp"), "omp\0\0");
    }

    #[test]
    fn opencode_model_cache_key_follows_config_file_fingerprint() {
        let directory = std::env::temp_dir().join(format!(
            "rune-opencode-config-fingerprint-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let config_path = directory.join("opencode.json");
        std::fs::write(&config_path, r#"{"provider":{}}"#).unwrap();
        let instance = resolved_instance_for_cache_test(
            "opencode-work",
            "opencode",
            false,
            json!({}),
            vec![
                (
                    "OPENCODE_CONFIG".to_string(),
                    config_path.to_string_lossy().to_string(),
                ),
                ("OPENCODE_DISABLE_PROJECT_CONFIG".to_string(), "true".to_string()),
            ],
            true,
        );
        let payload = json!({
            "provider": "opencode",
            "instanceId": "opencode-work",
            "cwd": directory.to_string_lossy(),
        });
        let key_before = provider_model_cache_key(&payload, &instance);
        assert_eq!(key_before, provider_model_cache_key(&payload, &instance));
        let fields: Vec<Value> = serde_json::from_str(&key_before).unwrap();
        assert!(fields[13].is_string());

        std::fs::write(&config_path, r#"{"provider":{"renamed-model":{}}}"#).unwrap();
        let key_after = provider_model_cache_key(&payload, &instance);
        assert_ne!(key_before, key_after);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn fingerprint_environment_isolates_account_home_without_preparing_it() {
        let instance_id = format!(
            "opencode-fingerprint-{}",
            crate::orchestration_engine::uuid_v4()
        );
        let config_path = std::env::temp_dir().join(format!(
            "opencode-config-{}.jsonc",
            crate::orchestration_engine::uuid_v4()
        ));
        let instance = crate::provider_instances::ResolvedInstance {
            instance_id: instance_id.clone(),
            driver: "opencode".to_string(),
            display_name: "OpenCode".to_string(),
            enabled: true,
            is_default: false,
            config: json!({}),
            environment: vec![
                (
                    "OPENCODE_CONFIG".to_string(),
                    config_path.to_string_lossy().to_string(),
                ),
                ("OPENCODE_API_KEY".to_string(), "secret".to_string()),
            ],
            has_environment: true,
        };
        let isolated = provider_isolated_probe_home_path("opencode", &instance_id);
        let existed_before = std::path::Path::new(&isolated).exists();
        let environment = provider_fingerprint_environment(&instance).unwrap();
        if !existed_before {
            assert!(!std::path::Path::new(&isolated).exists());
        }
        let value = |name: &str| {
            environment
                .iter()
                .rev()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(value("HOME"), Some(isolated.as_str()));
        assert_eq!(
            value("XDG_CONFIG_HOME"),
            Some(
                std::path::Path::new(&isolated)
                    .join(".config")
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert_eq!(
            value("OPENCODE_CONFIG"),
            Some(config_path.to_string_lossy().as_ref())
        );
        assert_eq!(value("OPENCODE_API_KEY"), Some("secret"));
    }

    fn command_result(code: i32, stdout: &str, stderr: &str) -> CliCommandResult {
        CliCommandResult {
            code,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
        }
    }

    #[test]
    fn claude_auth_false_negative_and_credentials_match_upstream_rules() {
        let parsed = ParsedClaudeAuthStatus {
            status: "error",
            auth_status: "unauthenticated",
            message: Some("Claude is not authenticated. Run `claude auth login` and try again.".to_string()),
        };
        assert!(is_structured_claude_auth_false_negative_candidate(
            &command_result(0, r#"{"loggedIn":false}"#, ""),
            &parsed
        ));
        assert!(!is_structured_claude_auth_false_negative_candidate(
            &command_result(1, r#"{"loggedIn":false}"#, ""),
            &parsed
        ));
        assert!(!is_structured_claude_auth_false_negative_candidate(
            &command_result(0, r#"{"loggedIn":false}"#, "login required"),
            &parsed
        ));

        let now = 2_000;
        let usable_refresh = read_claude_cli_credentials_content(
            r#"{"claudeAiOauth":{"accessToken":"expired","refreshToken":"refresh","expiresAt":1,"subscriptionType":"pro"}}"#,
            now,
        );
        assert_eq!(
            usable_refresh,
            ClaudeCredentialsSummary {
                usable: true,
                subscription_type: Some("pro".to_string()),
            }
        );
        assert!(read_claude_cli_credentials_content(
            r#"{"claudeAiOauth":{"accessToken":"live","expiresAt":3000}}"#,
            now,
        )
        .usable);
        assert!(!read_claude_cli_credentials_content(
            r#"{"claudeAiOauth":{"accessToken":"expired","expiresAt":1}}"#,
            now,
        )
        .usable);
        assert!(!read_claude_cli_credentials_content(
            r#"{"claudeAiOauth":{"expiresAt":3000}}"#,
            now,
        )
        .usable);
    }

    #[test]
    fn claude_auth_output_parser_matches_upstream_cases() {
        let authenticated = command_result(
            0,
            r#"{"loggedIn":true,"authMethod":"claude.ai","subscriptionType":"max","email":"dev@example.com","orgName":"Example Org"}"#,
            "",
        );
        assert_eq!(
            parse_claude_auth_status_output(&authenticated),
            ParsedClaudeAuthStatus {
                status: "ready",
                auth_status: "authenticated",
                message: None,
            }
        );
        assert_eq!(
            extract_subscription_type_from_output(&authenticated).as_deref(),
            Some("max")
        );
        assert_eq!(
            extract_claude_auth_method_from_output(&authenticated).as_deref(),
            Some("claude.ai")
        );
        assert_eq!(
            claude_auth_metadata(Some("max"), Some("claude.ai")),
            Some(("max".to_string(), "Claude Max Subscription".to_string()))
        );
        assert_eq!(
            parse_claude_account_identity_from_output(&authenticated),
            (Some("dev@example.com".to_string()), Some("Example Org".to_string()))
        );

        let logged_out = command_result(0, r#"{"loggedIn":false}"#, "");
        assert_eq!(
            parse_claude_auth_status_output(&logged_out),
            ParsedClaudeAuthStatus {
                status: "error",
                auth_status: "unauthenticated",
                message: Some("Claude is not authenticated. Run `claude auth login` and try again.".to_string()),
            }
        );

        let unsupported = command_result(1, "", "error: unknown command 'auth'");
        assert_eq!(
            parse_claude_auth_status_output(&unsupported),
            ParsedClaudeAuthStatus {
                status: "warning",
                auth_status: "unknown",
                message: Some("Claude Agent authentication status command is unavailable in this version of Claude.".to_string()),
            }
        );

        let malformed_json = command_result(0, r#"{"status":"ok"}"#, "");
        assert_eq!(
            parse_claude_auth_status_output(&malformed_json).message.as_deref(),
            Some("Could not verify Claude authentication status from JSON output (missing auth marker).")
        );
        assert_eq!(
            parse_claude_auth_status_output(&command_result(0, "Logged in", "")),
            ParsedClaudeAuthStatus {
                status: "ready",
                auth_status: "authenticated",
                message: None,
            }
        );
        assert_eq!(
            claude_auth_metadata(None, Some("api-key")),
            Some(("apiKey".to_string(), "Claude API Key".to_string()))
        );
    }

    #[test]
    fn missing_spawn_error_matching_does_not_include_os_error_216() {
        assert!(is_missing_command_spawn_error("spawn claude ENOENT"));
        assert!(is_missing_command_spawn_error("program not found."));
        assert!(is_missing_command_spawn_error("The system cannot find the file specified. (os error 2)"));
        assert!(!is_missing_command_spawn_error(
            "This version of %1 is not compatible with the version of Windows you're running. (os error 216)"
        ));
    }

    #[test]
    fn generic_cli_version_parser_reads_first_semver_token() {
        assert_eq!(
            parse_generic_cli_version_output("claude-code 2.5.1-beta.2
"),
            Some("2.5.1-beta.2".to_string())
        );
        assert_eq!(
            parse_generic_cli_version_output("noise
v2.4.9"),
            Some("2.4.9".to_string())
        );
        assert_eq!(parse_generic_cli_version_output("development"), None);
    }

    #[cfg(windows)]
    #[test]
    fn invalid_windows_executable_is_version_failure_not_missing() {
        let path = std::env::temp_dir().join(format!(
            "synara-invalid-claude-{}.exe",
            std::process::id()
        ));
        std::fs::write(&path, b"not a real executable").unwrap();
        let instance = crate::provider_instances::ResolvedInstance {
            instance_id: "claude-version-test".to_string(),
            driver: "claudeAgent".to_string(),
            display_name: "Claude".to_string(),
            enabled: true,
            is_default: false,
            config: json!({}),
            environment: Vec::new(),
            has_environment: false,
        };
        let outcome = probe_claude_version(&path.to_string_lossy(), &instance);
        let _ = std::fs::remove_file(&path);
        assert!(matches!(outcome, CliVersionProbeOutcome::Failure(_)), "{outcome:?}");
    }

    #[test]
    fn claude_auto_runtime_mode_version_gate_matches_upstream() {
        assert!(!claude_auto_runtime_mode_supported("2.1.110"));
        assert!(claude_auto_runtime_mode_supported("2.1.111"));
        assert!(claude_auto_runtime_mode_supported("2.4.9"));
    }

    #[test]
    fn provider_settings_watch_comparison_ignores_only_new_thread_defaults() {
        let previous = json!({
            "newThreadDefaults": {"provider": "codex", "model": "one"},
            "providers": {"claudeAgent": {"binaryPath": ""}},
        });
        let defaults_only = json!({
            "newThreadDefaults": {"provider": "claudeAgent", "model": "two"},
            "providers": {"claudeAgent": {"binaryPath": ""}},
        });
        assert!(!settings_changed_beyond_new_thread_defaults(
            &previous,
            &defaults_only
        ));
        let provider_change = json!({
            "newThreadDefaults": {"provider": "claudeAgent", "model": "two"},
            "providers": {"claudeAgent": {"binaryPath": "claude-alt"}},
        });
        assert!(settings_changed_beyond_new_thread_defaults(
            &previous,
            &provider_change
        ));
    }

    #[test]
    fn legacy_claude_status_normalizes_to_upstream_instance_identity() {
        let legacy = json!({
            "provider": "claude",
            "displayName": "Claude",
            "installed": true,
            "available": true,
            "status": "ready",
            "installedVersion": "2.1.7"
        });
        let settings = json!({"providers": {}, "providerInstances": {}});
        let rows = project_provider_statuses(vec![normalize_provider_status(legacy)], &settings);
        let claude = rows
            .iter()
            .find(|row| row.get("provider").and_then(Value::as_str) == Some("claudeAgent"))
            .expect("legacy Claude row projects as claudeAgent");
        assert_eq!(claude["driver"], json!("claudeAgent"));
        assert_eq!(claude["instanceId"], json!("claudeAgent"));
        assert_eq!(claude["displayName"], json!("Claude"));
        assert_eq!(claude["version"], json!("2.1.7"));
    }

    #[test]
    fn provider_status_projection_adds_custom_instances_and_hides_removed_rows() {
        let statuses = vec![
            json!({
                "provider": "claudeAgent",
                "driver": "claudeAgent",
                "instanceId": "claudeAgent",
                "status": "ready",
                "available": true,
                "authStatus": "authenticated",
                "version": "2.1.7",
                "checkedAt": "2026-01-01T00:00:00Z"
            }),
            json!({
                "provider": "claudeAgent",
                "driver": "claudeAgent",
                "instanceId": "removed-work",
                "status": "ready",
                "available": true,
                "authStatus": "authenticated",
                "checkedAt": "2026-01-01T00:00:00Z"
            }),
        ];
        let settings = json!({
            "providers": {},
            "providerInstances": {
                "claude-work": {
                    "driver": "claudeAgent",
                    "displayName": "Claude Work",
                    "enabled": true,
                    "config": {"binaryPath": "claude-alt"}
                }
            }
        });
        let rows = project_provider_statuses(statuses, &settings);
        let claude_rows: Vec<_> = rows
            .iter()
            .filter(|row| row.get("driver").and_then(Value::as_str) == Some("claudeAgent"))
            .collect();
        assert_eq!(claude_rows.len(), 2);
        assert_eq!(claude_rows[0]["instanceId"], json!("claude-work"));
        assert_eq!(claude_rows[0]["displayName"], json!("Claude Work"));
        assert_eq!(claude_rows[0]["status"], json!("warning"));
        assert_eq!(
            claude_rows[0]["message"],
            json!("Provider instance has not been checked yet.")
        );
        assert_eq!(claude_rows[1]["instanceId"], json!("claudeAgent"));
        assert_eq!(claude_rows[1]["status"], json!("ready"));
        assert!(
            rows.iter().all(|row| row["instanceId"] != json!("removed-work")),
            "cache rows for removed instances must not be wire-visible"
        );
    }

    #[test]
    fn provider_status_projection_overlays_disabled_instances() {
        let statuses = vec![json!({
            "provider": "claudeAgent",
            "driver": "claudeAgent",
            "instanceId": "claudeAgent",
            "status": "ready",
            "available": true,
            "authStatus": "authenticated",
            "checkedAt": "2026-01-01T00:00:00Z"
        })];
        let settings = json!({
            "providers": {"claudeAgent": {"enabled": false}},
            "providerInstances": {}
        });
        let rows = project_provider_statuses(statuses, &settings);
        let claude = rows
            .iter()
            .find(|row| row.get("provider").and_then(Value::as_str) == Some("claudeAgent"))
            .expect("disabled Claude row");
        assert_eq!(claude["enabled"], json!(false));
        assert_eq!(claude["status"], json!("warning"));
        assert_eq!(claude["available"], json!(false));
        assert_eq!(
            claude["message"],
            json!(DISABLED_PROVIDER_STATUS_MESSAGE)
        );
        assert_eq!(claude["versionAdvisory"]["status"], json!("unknown"));
        assert_eq!(claude["versionAdvisory"]["canUpdate"], json!(false));
        assert_eq!(claude["versionAdvisory"]["updateCommand"], Value::Null);
    }

    #[test]
    fn provider_update_check_setting_suppresses_network_advisory_in_projection() {
        let status = json!({
            "provider": "claudeAgent",
            "driver": "claudeAgent",
            "instanceId": "claudeAgent",
            "status": "ready",
            "available": true,
            "authStatus": "authenticated",
            "version": "2.1.7",
            "checkedAt": "2026-01-01T00:00:00Z",
            "versionAdvisory": {
                "status": "behind_latest",
                "currentVersion": "2.1.7",
                "latestVersion": "2.1.347",
                "updateCommand": "claude update",
                "canUpdate": true,
                "checkedAt": "2026-01-01T00:00:00Z",
                "message": "Install the update now or review provider settings."
            }
        });
        let settings = json!({
            "enableProviderUpdateChecks": false,
            "providers": {},
            "providerInstances": {}
        });
        let rows = project_provider_statuses(vec![status], &settings);
        let claude = rows
            .iter()
            .find(|row| row.get("provider").and_then(Value::as_str) == Some("claudeAgent"))
            .expect("Claude row");
        assert_eq!(claude["versionAdvisory"]["status"], json!("unknown"));
        assert_eq!(claude["versionAdvisory"]["currentVersion"], json!("2.1.7"));
        assert_eq!(claude["versionAdvisory"]["latestVersion"], Value::Null);
        assert_eq!(claude["versionAdvisory"]["updateCommand"], Value::Null);
        assert_eq!(claude["versionAdvisory"]["canUpdate"], json!(false));
    }

    #[test]
    fn provider_update_state_is_volatile_and_stripped_from_persistent_shape() {
        let row = json!({
            "provider": "claudeAgent",
            "driver": "claudeAgent",
            "instanceId": "claudeAgent",
            "updateState": {"status": "failed", "startedAt": null, "finishedAt": null, "message": null, "output": null}
        });
        let rows = apply_volatile_provider_update_states(vec![row]);
        assert!(rows[0].get("updateState").is_none());

        let state = json!({
            "status": "succeeded",
            "startedAt": "2026-01-01T00:00:00Z",
            "finishedAt": "2026-01-01T00:00:01Z",
            "message": "Provider updated.",
            "output": null,
        });
        set_provider_update_state("claudeAgent", "claudeAgent", state.clone());
        let row = json!({
            "provider": "claudeAgent",
            "driver": "claudeAgent",
            "instanceId": "claudeAgent"
        });
        let rows = apply_volatile_provider_update_states(vec![row]);
        assert_eq!(rows[0]["updateState"], state);
        set_provider_update_state(
            "claudeAgent",
            "claudeAgent",
            json!({"status":"idle","startedAt":null,"finishedAt":null,"message":null,"output":null}),
        );

        let path = std::env::temp_dir().join(format!(
            "rune-provider-status-test-{}.json",
            std::process::id()
        ));
        write_provider_status_file(
            &path,
            &json!({
                "provider": "claudeAgent",
                "updateState": {"status":"failed","startedAt":null,"finishedAt":null,"message":null,"output":null}
            }),
        );
        let persisted: Value = serde_json::from_str(
            &std::fs::read_to_string(&path).expect("provider status test file"),
        )
        .expect("provider status json");
        assert!(persisted.get("updateState").is_none());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn claude_artifact_state_and_rows_match_upstream() {
        let compact = vec![json!({"name": "compact"})];
        assert_eq!(claude_artifacts_state(false, &compact), "disabled");
        assert_eq!(claude_artifacts_state(true, &compact), "unavailable");
        let with_slides = vec![json!({"name": "slides"})];
        assert_eq!(claude_artifacts_state(true, &with_slides), "available");
        assert_eq!(
            claude_artifacts_state_with_tools(
                true,
                &compact,
                Some(&["Artifact".to_string()])
            ),
            "available"
        );
        assert_eq!(
            claude_artifacts_state_with_tools(
                true,
                &with_slides,
                Some(&["Bash".to_string()])
            ),
            "unavailable"
        );

        let rows = claude_commands_with_artifact_rows(&compact, "disabled");
        assert_eq!(
            rows.iter()
                .filter_map(|row| row.get("name").and_then(Value::as_str))
                .collect::<Vec<_>>(),
            vec!["compact", "design", "slides"]
        );
        assert_eq!(
            rows[1].get("description").and_then(Value::as_str),
            Some("Make a new Design artifact from a brief")
        );
        let available = claude_commands_with_artifact_rows(&with_slides, "available");
        assert_eq!(available.len(), 1);

        let partial =
            claude_commands_with_artifact_rows(&[json!({"name": "design"})], "unavailable");
        assert_eq!(
            partial
                .iter()
                .filter_map(|row| row.get("name").and_then(Value::as_str))
                .collect::<Vec<_>>(),
            vec!["design", "slides"]
        );
    }

    #[test]
    fn droid_probe_result_maps_api_key_and_login_hint() {
        fn instance(environment: Vec<(&str, &str)>) -> crate::provider_instances::ResolvedInstance {
            crate::provider_instances::ResolvedInstance {
                instance_id: "droid-test".to_string(),
                driver: "droid".to_string(),
                display_name: "Droid".to_string(),
                enabled: true,
                is_default: false,
                config: json!({}),
                environment: environment
                    .into_iter()
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect(),
                has_environment: true,
            }
        }
        let settings = json!({"enableProviderUpdateChecks": false});
        let success = CliVersionProbeOutcome::Success(CliCommandResult {
            code: 0,
            stdout: "droid 0.35.1\n".to_string(),
            stderr: String::new(),
        });
        let mut keyed = json!({});
        apply_droid_probe_result(
            &mut keyed,
            &success,
            "droid",
            &instance(vec![("FACTORY_API_KEY", "secret")]),
            &settings,
        );
        assert_eq!(keyed["status"], json!("ready"));
        assert_eq!(keyed["authStatus"], json!("authenticated"));
        assert_eq!(keyed["authType"], json!("apiKey"));
        assert_eq!(keyed["authLabel"], json!("Factory API Key"));
        assert_eq!(keyed["version"], json!("0.35.1"));
        assert!(keyed.get("message").is_none());

        let mut unsigned = json!({});
        apply_droid_probe_result(
            &mut unsigned,
            &success,
            "droid",
            &instance(vec![("FACTORY_API_KEY", "")]),
            &settings,
        );
        assert_eq!(unsigned["authStatus"], json!("unknown"));
        assert_eq!(
            unsigned["message"],
            json!("Droid CLI is installed. Synara can use the CLI's cached device-pairing login; run `droid` to authenticate locally if needed, or set FACTORY_API_KEY.")
        );
        assert!(unsigned.get("authType").is_none());
    }

    #[test]
    fn droid_probe_result_maps_failure_and_unparseable_success() {
        let instance = crate::provider_instances::ResolvedInstance {
            instance_id: "droid-test".to_string(),
            driver: "droid".to_string(),
            display_name: "Droid".to_string(),
            enabled: true,
            is_default: false,
            config: json!({}),
            environment: vec![],
            has_environment: false,
        };
        let settings = json!({"enableProviderUpdateChecks": false});
        let mut failure = json!({});
        apply_droid_probe_result(
            &mut failure,
            &CliVersionProbeOutcome::Failure("spawn failed".to_string()),
            "droid",
            &instance,
            &settings,
        );
        assert_eq!(
            failure["message"],
            json!("Failed to execute Droid CLI health check: spawn failed.")
        );
        assert_eq!(failure["status"], json!("error"));
        assert_eq!(failure["authStatus"], json!("unknown"));
        assert!(failure.get("installed").is_none());

        let success = CliVersionProbeOutcome::Success(CliCommandResult {
            code: 0,
            stdout: "droid development\n".to_string(),
            stderr: String::new(),
        });
        let mut unparseable = json!({"version": "old", "installedVersion": "old"});
        apply_droid_probe_result(&mut unparseable, &success, "droid", &instance, &settings);
        assert_eq!(unparseable["status"], json!("ready"));
        assert!(unparseable.get("version").is_none());
        assert!(unparseable.get("installedVersion").is_none());
    }

    #[test]
    fn antigravity_probe_timeout_and_signed_out_mapping_match_upstream() {
        assert!(antigravity_signed_out("Please sign in to Antigravity"));
        assert!(antigravity_signed_out("Error: unauthorized"));
        assert!(!antigravity_signed_out("gemini-3-pro-high"));

        let instance = crate::provider_instances::ResolvedInstance {
            instance_id: "agy-test".to_string(),
            driver: "antigravity".to_string(),
            display_name: "Antigravity".to_string(),
            enabled: true,
            is_default: false,
            config: json!({}),
            environment: vec![],
            has_environment: false,
        };
        let mut timeout = json!({});
        apply_antigravity_probe_result(
            &mut timeout,
            &CliVersionProbeOutcome::Timeout,
            "agy",
            &instance,
            &json!({"enableProviderUpdateChecks": false}),
        );
        assert_eq!(timeout["status"], json!("warning"));
        assert_eq!(timeout["available"], json!(true));
        assert_eq!(timeout["authStatus"], json!("unknown"));
        assert_eq!(
            timeout["message"],
            json!("Antigravity CLI version check timed out.")
        );
    }

    #[test]
    fn opencode_external_server_status_maps_password_and_invalid_url() {
        fn instance(config: Value) -> crate::provider_instances::ResolvedInstance {
            crate::provider_instances::ResolvedInstance {
                instance_id: "opencode-test".to_string(),
                driver: "opencode".to_string(),
                display_name: "OpenCode".to_string(),
                enabled: true,
                is_default: false,
                config,
                environment: vec![],
                has_environment: false,
            }
        }
        let mut ready = json!({});
        apply_opencode_external_server_status(
            &mut ready,
            &instance(json!({
                "serverUrl": "https://opencode.example.com",
                "serverPassword": "secret",
                "experimentalWebSockets": true
            })),
        );
        assert_eq!(ready["status"], json!("ready"));
        assert_eq!(ready["authType"], json!("serverPassword"));
        assert_eq!(ready["authLabel"], json!("Configured server password"));
        assert_eq!(
            ready["message"],
            json!("OpenCode will use the configured server at https://opencode.example.com with experimental WebSockets enabled.")
        );

        let mut invalid = json!({});
        apply_opencode_external_server_status(
            &mut invalid,
            &instance(json!({"serverUrl": "not a url"})),
        );
        assert_eq!(invalid["status"], json!("error"));
        assert_eq!(invalid["available"], json!(false));
        assert_eq!(
            invalid["message"],
            json!("Configured OpenCode server URL is invalid.")
        );
    }

    #[test]
    fn opencode_probe_failure_and_success_messages_match_upstream() {
        let settings = json!({"enableProviderUpdateChecks": false});
        let mut missing = json!({});
        apply_opencode_probe_result(
            &mut missing,
            &CliVersionProbeOutcome::Missing,
            "opencode",
            &settings,
        );
        assert_eq!(missing["installed"], json!(false));
        assert_eq!(
            missing["message"],
            json!("OpenCode CLI (`opencode`) is not installed or not on PATH.")
        );

        let success = CliVersionProbeOutcome::Success(CliCommandResult {
            code: 0,
            stdout: "opencode 1.2.3\n".to_string(),
            stderr: String::new(),
        });
        let mut ready = json!({});
        apply_opencode_probe_result(&mut ready, &success, "opencode", &settings);
        assert_eq!(ready["status"], json!("ready"));
        assert_eq!(ready["authStatus"], json!("unknown"));
        assert_eq!(ready["version"], json!("1.2.3"));
        assert_eq!(
            ready["message"],
            json!("OpenCode CLI is installed. Configure provider credentials inside OpenCode as needed.")
        );
    }

    #[test]
    fn pi_and_omp_probe_messages_match_upstream() {
        fn instance(driver: &str, config: Value) -> crate::provider_instances::ResolvedInstance {
            crate::provider_instances::ResolvedInstance {
                instance_id: format!("{driver}-test"),
                driver: driver.to_string(),
                display_name: driver.to_string(),
                enabled: true,
                is_default: false,
                config,
                environment: vec![],
                has_environment: false,
            }
        }
        let settings = json!({"enableProviderUpdateChecks": false});
        let pi_instance = instance("pi", json!({"agentDir": "C:\\pi-agent"}));
        let pi_success = CliVersionProbeOutcome::Success(CliCommandResult {
            code: 0,
            stdout: "pi 0.8.1\n".to_string(),
            stderr: String::new(),
        });
        let mut pi = json!({});
        apply_pi_probe_result(&mut pi, &pi_success, "pi", false, &pi_instance, &settings);
        assert_eq!(pi["status"], json!("ready"));
        assert_eq!(pi["version"], json!("0.8.1"));
        assert_eq!(
            pi["message"],
            json!("Pi CLI is installed. Synara will use Pi agent dir C:\\pi-agent.")
        );

        let mut pi_missing = json!({});
        apply_pi_probe_result(
            &mut pi_missing,
            &CliVersionProbeOutcome::Missing,
            "pi",
            false,
            &pi_instance,
            &settings,
        );
        assert_eq!(pi_missing["installed"], json!(false));
        assert!(pi_missing["message"].as_str().unwrap().contains("npm install -g @earendil-works/pi-coding-agent"));

        let omp_instance = instance("omp", json!({"agentDir": "C:\\omp-agent"}));
        let omp_success = CliVersionProbeOutcome::Success(CliCommandResult {
            code: 0,
            stdout: "omp 2.0.0\n".to_string(),
            stderr: String::new(),
        });
        let mut omp = json!({});
        apply_omp_probe_result(&mut omp, &omp_success, "omp", &omp_instance, &settings);
        assert_eq!(omp["status"], json!("ready"));
        assert_eq!(
            omp["message"],
            json!("OMP CLI is installed. Synara will use the OMP agent dir C:\\omp-agent.")
        );

        let mut omp_timeout = json!({});
        apply_omp_probe_result(
            &mut omp_timeout,
            &CliVersionProbeOutcome::Timeout,
            "omp",
            &omp_instance,
            &settings,
        );
        assert_eq!(omp_timeout["status"], json!("error"));
        assert_eq!(
            omp_timeout["message"],
            json!("OMP CLI health check timed out before Synara could verify the installed version.")
        );
    }

    #[test]
    fn codex_version_and_auth_parsers_match_upstream() {
        assert_eq!(parse_codex_cli_version("codex-cli 0.124.0"), Some("0.124.0".to_string()));
        assert_eq!(parse_codex_cli_version("codex-cli 0.124"), Some("0.124.0".to_string()));
        assert_eq!(parse_codex_cli_version("codex development"), None);
        assert_eq!(compare_codex_versions("0.124.0", "0.124.0"), std::cmp::Ordering::Equal);
        assert_eq!(compare_codex_versions("0.124.0-alpha.1", "0.124.0"), std::cmp::Ordering::Less);
        assert_eq!(compare_codex_versions("0.124.0-alpha.2", "0.124.0-alpha.10"), std::cmp::Ordering::Less);

        let json_auth = CliCommandResult {
            code: 0,
            stdout: r#"{"authenticated":true,"authMethod":"chatgpt","account":{"planType":"plus"}}"#.to_string(),
            stderr: String::new(),
        };
        let parsed = parse_codex_auth_status(&json_auth);
        assert_eq!(parsed.status, "ready");
        assert_eq!(parsed.auth_status, "authenticated");
        assert_eq!(parsed.voice_transcription_available, Some(true));
        assert_eq!(extract_codex_account_type(&json_auth), Some("chatgpt"));

        let api_key = CliCommandResult {
            code: 0,
            stdout: String::new(),
            stderr: "Logged in using an API key\n".to_string(),
        };
        let parsed = parse_codex_auth_status(&api_key);
        assert_eq!(parsed.auth_status, "authenticated");
        assert_eq!(parsed.voice_transcription_available, Some(false));
        assert_eq!(extract_codex_account_type(&api_key), Some("apiKey"));

        let signed_out = CliCommandResult {
            code: 1,
            stdout: String::new(),
            stderr: "Not logged in\n".to_string(),
        };
        let parsed = parse_codex_auth_status(&signed_out);
        assert_eq!(parsed.status, "error");
        assert_eq!(parsed.auth_status, "unauthenticated");
        assert_eq!(
            parsed.message.as_deref(),
            Some("Codex CLI is not authenticated. Run `codex login` and try again.")
        );

        let missing_marker = CliCommandResult {
            code: 0,
            stdout: r#"{"account":{}}"#.to_string(),
            stderr: String::new(),
        };
        let parsed = parse_codex_auth_status(&missing_marker);
        assert_eq!(parsed.status, "warning");
        assert_eq!(
            parsed.message.as_deref(),
            Some("Could not verify Codex authentication status from JSON output (missing auth marker).")
        );
    }

    #[test]
    fn codex_config_and_auth_label_helpers_match_upstream() {
        assert_eq!(
            parse_codex_config_model_provider("model_provider = \"openai\"\n[model_providers.openai]\n"),
            Some("openai".to_string())
        );
        assert_eq!(
            parse_codex_config_model_provider("#x\nmodel_provider='portkey'\n"),
            Some("portkey".to_string())
        );
        assert!(codex_file_credential_store(""));
        assert!(codex_file_credential_store("cli_auth_credentials_store = \"file\""));
        assert!(!codex_file_credential_store("cli_auth_credentials_store = \"keyring\""));
        assert_eq!(
            codex_account_auth_label(Some("apiKey"), None).as_deref(),
            Some("OpenAI API Key")
        );
        assert_eq!(
            codex_account_auth_label(Some("chatgpt"), Some("plus")).as_deref(),
            Some("ChatGPT Plus Subscription")
        );
        assert_eq!(
            codex_account_auth_label(Some("chatgpt"), Some("custom_plan")).as_deref(),
            Some("Custom Plan")
        );
    }

    #[test]
    fn cursor_auth_and_model_parsers_match_upstream() {
        let signed_out = CliCommandResult {
            code: 1,
            stdout: String::new(),
            stderr: "Not logged in\n".to_string(),
        };
        let parsed = parse_cursor_auth_status(&signed_out);
        assert_eq!(parsed.status, "error");
        assert_eq!(parsed.auth_status, "unauthenticated");
        assert_eq!(
            parsed.message.as_deref(),
            Some("Cursor Agent is not authenticated. Run `cursor-agent login` and try again.")
        );

        let logged_in = CliCommandResult {
            code: 0,
            stdout: "Logged in\n".to_string(),
            stderr: String::new(),
        };
        assert_eq!(parse_cursor_auth_status(&logged_in).auth_status, "authenticated");

        let unknown = CliCommandResult {
            code: 0,
            stdout: "OK\n".to_string(),
            stderr: String::new(),
        };
        let parsed = parse_cursor_auth_status(&unknown);
        assert_eq!(parsed.status, "warning");
        assert_eq!(
            parsed.message.as_deref(),
            Some("Cursor Agent is installed, but Synara could not verify authentication status.")
        );

        assert!(cursor_models_output_has_models("header\nclaude-4.5-opus - Claude Opus\n"));
        assert!(!cursor_models_output_has_models("claude-4.5-opus\n"));
    }

    #[test]
    fn grok_auth_state_matches_upstream() {
        fn instance(environment: Vec<(&str, &str)>) -> crate::provider_instances::ResolvedInstance {
            crate::provider_instances::ResolvedInstance {
                instance_id: "grok-test".to_string(),
                driver: "grok".to_string(),
                display_name: "Grok".to_string(),
                enabled: true,
                is_default: false,
                config: json!({}),
                environment: environment
                    .into_iter()
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect(),
                has_environment: true,
            }
        }
        let settings = json!({"enableProviderUpdateChecks": false});
        let success = CliVersionProbeOutcome::Success(CliCommandResult {
            code: 0,
            stdout: "grok 1.0.0\n".to_string(),
            stderr: String::new(),
        });

        let api_instance = instance(vec![("XAI_API_KEY", "xai-test")]);
        let mut api_key = json!({});
        apply_grok_probe_result(&mut api_key, &success, "grok", &api_instance, &settings);
        assert_eq!(api_key["authStatus"], json!("authenticated"));
        assert_eq!(api_key["authType"], json!("apiKey"));
        assert_eq!(api_key["authLabel"], json!("xAI API Key"));

        let root = std::env::temp_dir().join(format!(
            "synara-grok-health-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("auth.json"),
            r#"{"https://auth.x.ai/v1":{"key":"cached-token","expires_at":"2999-01-01T00:00:00Z"}}"#,
        )
        .unwrap();
        let cached_instance = instance(vec![
            ("XAI_API_KEY", ""),
            ("GROK_CODE_XAI_API_KEY", ""),
            ("GROK_HOME", root.to_str().unwrap()),
        ]);
        let mut cached = json!({});
        apply_grok_probe_result(&mut cached, &success, "grok", &cached_instance, &settings);
        assert_eq!(cached["authStatus"], json!("authenticated"));
        assert_eq!(cached["authType"], json!("grokLogin"));
        assert_eq!(cached["authLabel"], json!("Grok Account"));

        std::fs::write(
            root.join("auth.json"),
            r#"{"https://auth.x.ai/v1":{"key":"cached-token","expires_at":"2000-01-01T00:00:00Z"}}"#,
        )
        .unwrap();
        let mut signed_out = json!({});
        apply_grok_probe_result(&mut signed_out, &success, "grok", &cached_instance, &settings);
        assert_eq!(signed_out["authStatus"], json!("unknown"));
        assert_eq!(
            signed_out["message"],
            json!("Grok CLI is installed. Run `grok` to authenticate locally, or set XAI_API_KEY before starting a session.")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn devin_doctor_impact_maps_failures() {
        let report = br#"{"ok":false,"checks":[{"check":"Git","status":"fail","detail":"missing","code":"git"},{"check":"Node","status":"pass"}]}"#;
        let (kind, message) = devin_doctor_impact(report).unwrap();
        assert_eq!(kind, "degraded");
        assert!(message.contains("Git (git): missing"));
    }

    #[test]
    fn devin_doctor_impact_maps_unknown_status_to_notice() {
        let report = br#"{"ok":true,"checks":[{"check":"Future","status":"new-status"}]}"#;
        let (kind, message) = devin_doctor_impact(report).unwrap();
        assert_eq!(kind, "notice");
        assert!(message.contains("Future"));
    }

    #[test]
    fn devin_pairing_catalog_uses_canonical_standard_speed_values() {
        let families = vec![json!({
            "slug": "fusion",
            "name": "Devin Fusion",
            "variants": [
                {"model": "fusion-claude-opus-5-5-high-sidekick-swe-2-medium", "label": "Claude Opus 5.5 High + SWE 2 Medium"},
                {"model": "fusion-claude-opus-5-5-high-fast-sidekick-swe-2-medium", "label": "Claude Opus 5.5 High Fast + SWE 2 Medium"},
                {"model": "fusion-claude-opus-5-5-medium-sidekick-swe-2-medium", "label": "Claude Opus 5.5 Medium + SWE 2 Medium"}
            ]
        })];
        let models = merge_devin_models(families);
        assert_eq!(models.len(), 1);
        let model = &models[0];
        let pairing = model
            .get("pairingVariants")
            .and_then(Value::as_array)
            .unwrap();
        assert_eq!(pairing.len(), 1);
        assert_eq!(
            pairing[0].get("model").and_then(Value::as_str),
            Some("fusion-claude-opus-5-5-high-sidekick-swe-2-medium")
        );
        assert_eq!(
            pairing[0].get("compactLabel").and_then(Value::as_str),
            Some("Claude Opus 5.5 + SWE 2 Medium")
        );
        assert!(model.get("supportsFastMode").is_none());
        let efforts = model
            .get("supportedReasoningEfforts")
            .and_then(Value::as_array)
            .unwrap();
        assert_eq!(
            efforts
                .iter()
                .filter_map(|entry| entry.get("value").and_then(Value::as_str))
                .collect::<Vec<_>>(),
            vec!["low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(
            model.get("defaultReasoningEffort").and_then(Value::as_str),
            Some("max")
        );
        let descriptors = model
            .get("modelVariants")
            .and_then(Value::as_array)
            .unwrap();
        assert!(
            descriptors
                .iter()
                .all(|variant| variant.get("label").is_some())
        );
    }

    #[test]
    fn devin_pairing_parts_reject_non_pairing_models() {
        let non_pairing = vec![json!({"model": "swe-2-1"}), json!({"model": "fusion-opus"})];
        assert!(devin_pairing_variants("swe-2-1", &non_pairing).is_empty());
        assert!(devin_pairing_variants("fusion", &non_pairing).is_empty());
    }

    #[cfg(windows)]
    fn hanging_omp_command(marker: &std::path::Path) -> std::process::Command {
        let script = marker.with_extension("cmd");
        let body = format!(
            "@echo off\r\nping -n 2 127.0.0.1 >nul\r\necho late>\"{}\"\r\n",
            marker.display()
        );
        std::fs::write(&script, body).unwrap();
        let mut command = std::process::Command::new("cmd");
        command.arg("/C").arg(&script);
        command
    }

    #[cfg(not(windows))]
    fn hanging_omp_command(marker: &std::path::Path) -> std::process::Command {
        use std::os::unix::fs::PermissionsExt;
        let script = marker.with_extension("sh");
        let body = format!("sleep 1\necho late > '{}'\n", marker.display());
        std::fs::write(&script, body).unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        let mut command = std::process::Command::new("sh");
        command.arg(&script);
        command
    }

    #[test]
    fn omp_model_discovery_timeout_returns_upstream_error_and_kills_child() {
        let unique = crate::orchestration_engine::uuid_v4();
        let dir = std::env::temp_dir().join(format!("rune-omp-timeout-{unique}"));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("late-marker.txt");
        let command = hanging_omp_command(&marker);
        let started = std::time::Instant::now();
        let error = run_omp_model_list_command(command, std::time::Duration::from_millis(150))
            .expect_err("hanging omp models child must time out");
        assert_eq!(error.0, "Timed out while discovering Omp models via CLI.");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "timeout must not block on the hanging child"
        );
        std::thread::sleep(std::time::Duration::from_millis(1500));
        assert!(
            !marker.exists(),
            "the timed-out omp discovery child must be killed before it writes the marker"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
