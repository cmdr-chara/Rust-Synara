//! Pi OpenCode model catalog, ported from upstream `piOpenCodeCatalog.ts`.
//!
//! Upstream registers the validated catalog into the in-process SDK runtime.
//! The Rust backend drives the official `pi` CLI as a subprocess instead, so
//! the same outcome is reached through the SDK's native composition point:
//! `<agentDir>/models.json`, which the official CLI merges over its built-in
//! provider base on every start. User-defined entries always win collisions,
//! matching upstream's "user registrations still win" ordering.
//!
//! Everything fetched is public metadata: no credentials are read, written,
//! or replayed — `auth.json` is only ever probed for the presence of the
//! `opencode` key, never its value, and `models.json` provider `apiKey`
//! configuration is inspected only to mirror upstream configured-auth gating.

use crate::acp_runner::err;
use crate::todo::WsErr;
use serde_json::{Value, json};
use std::sync::{LazyLock, Mutex};

const CATALOG_URL: &str = "https://pi.dev/api/models/providers/opencode";
const INVENTORY_URL: &str = "https://opencode.ai/inference/v1/models";
const CATALOG_TTL_MS: i64 = 60_000;
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

fn base_urls(api: &str) -> Option<&'static [&'static str]> {
    match api {
        "anthropic-messages" => Some(&[
            "https://opencode.ai/inference/anthropic",
            "https://opencode.ai/inference",
            "https://opencode.ai/zen",
        ]),
        "google-generative-ai" => Some(&[
            "https://opencode.ai/inference/google/v1beta",
            "https://opencode.ai/inference/v1",
            "https://opencode.ai/zen/v1",
        ]),
        "openai-responses" => Some(&[
            "https://opencode.ai/inference/openai/v1",
            "https://opencode.ai/inference",
            "https://opencode.ai/zen/v1",
        ]),
        "openai-completions" => Some(&[
            "https://opencode.ai/inference/openai/v1",
            "https://opencode.ai/inference",
            "https://opencode.ai/zen/v1",
        ]),
        _ => None,
    }
}

/// Exact upstream `isCatalogModel` validation: only advertise models whose
/// complete Pi protocol metadata is known and whose baseUrl sits inside the
/// pinned allowlist for their API flavor.
fn is_catalog_model(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    let id_ok = obj
        .get("id")
        .and_then(Value::as_str)
        .map(|id| !id.is_empty() && id.trim() == id)
        .unwrap_or(false);
    let name_ok = obj
        .get("name")
        .and_then(Value::as_str)
        .map(|n| !n.trim().is_empty())
        .unwrap_or(false);
    if !id_ok || !name_ok || obj.get("provider").and_then(Value::as_str) != Some("opencode") {
        return false;
    }
    let api = obj.get("api").and_then(Value::as_str).unwrap_or("");
    let base_url = obj.get("baseUrl").and_then(Value::as_str).unwrap_or("");
    let Some(allowed) = base_urls(api) else {
        return false;
    };
    if !allowed.contains(&base_url) {
        return false;
    }
    if obj.get("reasoning").and_then(Value::as_bool).is_none() {
        return false;
    }
    let input_ok = obj
        .get("input")
        .and_then(Value::as_array)
        .map(|items| {
            items.iter().any(|i| i.as_str() == Some("text"))
                && items
                    .iter()
                    .all(|i| matches!(i.as_str(), Some("text") | Some("image")))
        })
        .unwrap_or(false);
    if !input_ok {
        return false;
    }
    for key in ["contextWindow", "maxTokens"] {
        if obj
            .get(key)
            .and_then(Value::as_f64)
            .map(|n| n.is_finite() && n > 0.0)
            != Some(true)
        {
            return false;
        }
    }
    let Some(cost) = obj.get("cost").and_then(Value::as_object) else {
        return false;
    };
    ["input", "output", "cacheRead", "cacheWrite"]
        .iter()
        .all(|key| {
            cost.get(*key)
                .and_then(Value::as_f64)
                .map(|n| n.is_finite() && n >= 0.0)
                == Some(true)
        })
}

/// Port of `parsePiOpenCodeCatalog`: intersect the catalog with the live
/// inventory and strip anything that could supply authentication or
/// arbitrary request headers.
pub fn parse_pi_opencode_catalog(catalog: &Value, inventory: &Value) -> Result<Vec<Value>, WsErr> {
    let data = inventory.get("data").and_then(Value::as_array);
    let valid_inventory = data
        .map(|items| {
            !items.is_empty()
                && items.iter().all(|item| {
                    item.get("id")
                        .and_then(Value::as_str)
                        .map(|id| !id.trim().is_empty())
                        == Some(true)
                })
        })
        .unwrap_or(false);
    if !catalog.is_object() || !valid_inventory {
        return Err(err("Invalid OpenCode model inventory"));
    }
    let active: std::collections::HashSet<&str> = data
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("id").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    let mut models: Vec<Value> = catalog
        .as_object()
        .map(|obj| {
            obj.values()
                .filter(|v| is_catalog_model(v))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    models.retain(|m| {
        m.get("id")
            .and_then(Value::as_str)
            .map(|id| active.contains(id))
            == Some(true)
    });
    if models.is_empty() {
        return Err(err("No supported OpenCode models in catalog"));
    }
    // Public metadata must not supply authentication or arbitrary headers.
    for model in &mut models {
        if let Some(obj) = model.as_object_mut() {
            obj.remove("headers");
        }
    }
    Ok(models)
}

struct Cache {
    models: Vec<Value>,
    fetched_at_ms: i64,
}
static PUBLIC_CATALOG: LazyLock<Mutex<Option<Cache>>> = LazyLock::new(|| Mutex::new(None));

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Blocking HTTP inside an isolated thread: reqwest's blocking client panics
/// when dropped in async context. Same hardening as upstream outboundHttp:
/// 5s timeout, response byte cap, no redirects.
fn fetch_json(url: &str) -> Result<Value, WsErr> {
    let url_owned = url.to_string();
    std::thread::scope(|scope| {
        scope
            .spawn(move || -> Result<Value, String> {
                let client = reqwest::blocking::Client::builder()
                    .timeout(std::time::Duration::from_secs(5))
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .map_err(|e| e.to_string())?;
                let response = client.get(&url_owned).send().map_err(|e| e.to_string())?;
                if response.status().as_u16() != 200 {
                    return Err("OpenCode catalog unavailable".to_string());
                }
                let bytes = response.bytes().map_err(|e| e.to_string())?;
                if bytes.len() > MAX_RESPONSE_BYTES {
                    return Err("OpenCode catalog response too large".to_string());
                }
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())
            })
            .join()
            .map_err(|_| err("catalog fetch thread panicked"))?
            .map_err(|e| err(e))
    })
}

fn opencode_auth_present(agent_dir: &std::path::Path) -> bool {
    // Presence of the key only — the value is a credential and never read.
    std::fs::read_to_string(agent_dir.join("auth.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|v| v.get("opencode").map(|_| true))
        .unwrap_or(false)
}

fn strip_bom(content: &str) -> &str {
    content.strip_prefix('\u{feff}').unwrap_or(content)
}

/// Match upstream `stripJsonComments`: remove `//` line comments and trailing
/// commas before `}`/`]` while leaving string literals untouched.
fn strip_json_comments(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut without_comments = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    let mut in_string = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            without_comments.push(byte);
            if byte == b'\\' && index + 1 < bytes.len() {
                without_comments.push(bytes[index + 1]);
                index += 2;
                continue;
            }
            if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = true;
            without_comments.push(byte);
            index += 1;
            continue;
        }
        if byte == b'/' && index + 1 < bytes.len() && bytes[index + 1] == b'/' {
            index += 2;
            while index < bytes.len() && bytes[index] != b'\n' {
                index += 1;
            }
            continue;
        }
        without_comments.push(byte);
        index += 1;
    }
    let bytes = without_comments.as_slice();
    let mut result = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    let mut in_string = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            result.push(byte);
            if byte == b'\\' && index + 1 < bytes.len() {
                result.push(bytes[index + 1]);
                index += 2;
                continue;
            }
            if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = true;
            result.push(byte);
            index += 1;
            continue;
        }
        if byte == b',' {
            let mut next = index + 1;
            while next < bytes.len() && bytes[next].is_ascii_whitespace() {
                next += 1;
            }
            if next < bytes.len() && matches!(bytes[next], b'}' | b']') {
                index += 1;
                continue;
            }
        }
        result.push(byte);
        index += 1;
    }
    String::from_utf8(result).unwrap_or_else(|_| input.to_string())
}

/// Upstream `ModelConfig.load` parses models.json as BOM-prefixed JSON with
/// line comments and trailing commas; malformed content fails closed to an
/// empty config.
fn parse_models_json(text: &str) -> Option<Value> {
    serde_json::from_str(&strip_json_comments(strip_bom(text))).ok()
}

fn read_models_json(agent_dir: &std::path::Path) -> Value {
    std::fs::read_to_string(agent_dir.join("models.json"))
        .ok()
        .and_then(|text| parse_models_json(&text))
        .unwrap_or_else(|| json!({}))
}

fn is_env_var_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    matches!(bytes.first(), Some(byte) if byte.is_ascii_alphabetic() || *byte == b'_')
        && bytes
            .iter()
            .skip(1)
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

/// Extract env variable references the way upstream `resolve-config-value`
/// parses `$NAME`, `${NAME}`, with `$$` and `$!` escapes.
fn config_value_env_var_names(config: &str) -> Vec<String> {
    let bytes = config.as_bytes();
    let mut names = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        let Some(offset) = config[index..].find('$') else {
            break;
        };
        let dollar = index + offset;
        index = dollar + 1;
        if index >= bytes.len() {
            break;
        }
        match bytes[index] {
            b'$' | b'!' => index += 1,
            b'{' => {
                let Some(close_offset) = config[index + 1..].find('}') else {
                    continue;
                };
                let close = index + 1 + close_offset;
                let name = &config[index + 1..close];
                if is_env_var_name(name) {
                    names.push(name.to_string());
                }
                index = close + 1;
            }
            byte if byte.is_ascii_alphabetic() || byte == b'_' => {
                let mut end = index + 1;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                {
                    end += 1;
                }
                names.push(config[index..end].to_string());
                index = end;
            }
            _ => {}
        }
    }
    names
}

fn configured_provider_api_key_present(
    api_key: &str,
    env_value: &dyn Fn(&str) -> Option<String>,
) -> bool {
    // Command configs count as configured in upstream's configured-auth probe;
    // the SDK only resolves their output when building an isolated runtime.
    if api_key.starts_with('!') {
        return true;
    }
    let env_names = config_value_env_var_names(api_key);
    if env_names.is_empty() {
        return !api_key.is_empty();
    }
    env_names
        .iter()
        .all(|name| env_value(name).is_some_and(|value| !value.trim().is_empty()))
}

fn models_provider_api_key_configured(
    agent_dir: &std::path::Path,
    env_value: &dyn Fn(&str) -> Option<String>,
) -> bool {
    let existing = read_models_json(agent_dir);
    existing
        .pointer("/providers/opencode/apiKey")
        .and_then(Value::as_str)
        .is_some_and(|api_key| configured_provider_api_key_present(api_key, env_value))
}

/// Match upstream `runtime.hasConfiguredAuth("opencode")`: a stored `auth.json`
/// entry, `OPENCODE_API_KEY` in the effective environment, or a provider
/// `apiKey` configured in `models.json` all count as configured auth.
fn opencode_configured_auth_present(
    agent_dir: &std::path::Path,
    env_value: &dyn Fn(&str) -> Option<String>,
) -> bool {
    opencode_auth_present(agent_dir)
        || env_value("OPENCODE_API_KEY").is_some_and(|value| !value.trim().is_empty())
        || models_provider_api_key_configured(agent_dir, env_value)
}

/// Match upstream's `runtime.getModels("opencode")` guard: a configured
/// protocol route outside the pinned allowlist owns the user's endpoint and
/// must not be replaced by the public catalog. Provider-level `api` and
/// `baseUrl` act as defaults for model entries that omit them.
fn model_route_outside_allowlist(
    model: &Value,
    provider_api: Option<&str>,
    provider_base_url: Option<&str>,
) -> bool {
    let Some(api) = model
        .get("api")
        .and_then(Value::as_str)
        .or(provider_api)
    else {
        return false;
    };
    let Some(allowed) = base_urls(api) else {
        return true;
    };
    match model
        .get("baseUrl")
        .and_then(Value::as_str)
        .or(provider_base_url)
    {
        Some(base_url) => !allowed.contains(&base_url),
        None => false,
    }
}

/// Reconstruct the composed chat model view upstream's `runtime.getModels("opencode")`
/// exposes for `providers.opencode`: `models` entries (same-id entries replace
/// earlier ones) with `modelOverrides` entries merged onto their matching model,
/// and unmatched override entries kept as configured models.
fn composed_opencode_models(provider: Option<&Value>) -> Vec<Value> {
    let Some(provider) = provider.and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut models: Vec<Value> = Vec::new();
    if let Some(entries) = provider.get("models").and_then(Value::as_array) {
        for entry in entries {
            let Some(entry_obj) = entry.as_object() else {
                continue;
            };
            let id = entry_obj.get("id").and_then(Value::as_str);
            if let Some(id) = id {
                if let Some(existing) = models
                    .iter_mut()
                    .find(|model| model.get("id").and_then(Value::as_str) == Some(id))
                {
                    *existing = entry.clone();
                    continue;
                }
            }
            models.push(entry.clone());
        }
    }
    if let Some(overrides) = provider.get("modelOverrides").and_then(Value::as_object) {
        for (id, override_value) in overrides {
            let Some(override_obj) = override_value.as_object() else {
                continue;
            };
            if let Some(existing) = models
                .iter_mut()
                .find(|model| model.get("id").and_then(Value::as_str) == Some(id.as_str()))
                .and_then(Value::as_object_mut)
            {
                for (key, value) in override_obj {
                    if key != "id" {
                        existing.insert(key.clone(), value.clone());
                    }
                }
            } else {
                let mut composed = override_obj.clone();
                composed.insert("id".to_string(), Value::String(id.clone()));
                models.push(Value::Object(composed));
            }
        }
    }
    models
}

fn provider_route_outside_allowlist(
    provider_api: Option<&str>,
    provider_base_url: Option<&str>,
) -> bool {
    let Some(api) = provider_api else {
        return false;
    };
    let Some(allowed) = base_urls(api) else {
        return true;
    };
    provider_base_url.is_some_and(|base_url| !allowed.contains(&base_url))
}

fn write_atomic(path: &std::path::Path, content: &str) -> Result<(), WsErr> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, content).map_err(|e| err(format!("models.json write: {e}")))?;
    std::fs::rename(&tmp, path).map_err(|e| err(format!("models.json rename: {e}")))?;
    Ok(())
}

fn environment_key_matches(key: &str, name: &str) -> bool {
    if cfg!(windows) {
        key.eq_ignore_ascii_case(name)
    } else {
        key == name
    }
}

fn environment_present(environment: &[(String, String)], name: &str) -> bool {
    environment
        .iter()
        .any(|(key, _)| environment_key_matches(key, name))
}

fn environment_value(environment: &[(String, String)], name: &str) -> Option<String> {
    environment
        .iter()
        .rev()
        .find(|(key, _)| environment_key_matches(key, name))
        .map(|(_, value)| value.clone())
}

fn selected_environment_value(environment: &[(String, String)], name: &str) -> Option<String> {
    environment
        .iter()
        .find(|(key, _)| key.to_uppercase() == name)
        .map(|(_, value)| value.clone())
}

fn trim_non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn absolute_selected_path(value: Option<String>) -> Option<String> {
    let value = value?;
    let trimmed = value.trim();
    if trimmed.is_empty() || !crate::provider_cache::probe_path_is_absolute(trimmed) {
        return None;
    }
    Some(trimmed.to_string())
}

fn expand_home_path(value: &str, home: &str) -> String {
    if value == "~" {
        return home.to_string();
    }
    match value.strip_prefix("~/") {
        Some(rest) => std::path::Path::new(home)
            .join(rest)
            .to_string_lossy()
            .to_string(),
        None => value.to_string(),
    }
}

/// Resolve the pi agent dir for the home a child process will inherit:
/// `PI_CODING_AGENT_DIR` wins, else `<home>/.pi/agent` — the SDK default.
pub fn agent_dir_for_home(home: &str) -> std::path::PathBuf {
    match std::env::var("PI_CODING_AGENT_DIR")
        .ok()
        .and_then(|value| trim_non_empty(Some(value.as_str())))
    {
        Some(dir) => std::path::PathBuf::from(expand_home_path(&dir, home)),
        None => std::path::Path::new(home).join(".pi").join("agent"),
    }
}

fn pi_agent_dir_for_instance(
    instance: &crate::provider_instances::ResolvedInstance,
) -> std::path::PathBuf {
    const PROVIDER: &str = "pi";
    let selected_environment = crate::provider_instances::instance_start_environment(instance);
    let boundary = instance.has_environment || instance.instance_id != PROVIDER;
    let selected_home = match selected_environment_value(&selected_environment, "HOME") {
        Some(value) => absolute_selected_path(Some(value)),
        None => absolute_selected_path(selected_environment_value(
            &selected_environment,
            "USERPROFILE",
        )),
    };
    let isolated_home =
        crate::provider_cache::provider_isolated_probe_home_path(PROVIDER, &instance.instance_id);
    let os_home = crate::server_lifecycle::user_home_dir();
    let expansion_home = if boundary {
        selected_home
            .clone()
            .unwrap_or_else(|| isolated_home.clone())
    } else {
        selected_home.clone().unwrap_or(os_home.clone())
    };
    let configured_agent_dir =
        trim_non_empty(instance.config.get("agentDir").and_then(Value::as_str))
            .or_else(|| trim_non_empty(instance.config.get("profileDir").and_then(Value::as_str)))
            .and_then(|raw| {
                if raw == "~" || raw.starts_with("~/") {
                    Some(expand_home_path(&raw, &expansion_home))
                } else if !boundary || crate::provider_cache::probe_path_is_absolute(&raw) {
                    Some(raw)
                } else {
                    None
                }
            });
    let selected_agent_dir = absolute_selected_path(selected_environment_value(
        &selected_environment,
        "PI_CODING_AGENT_DIR",
    ));
    if !boundary && configured_agent_dir.is_none() && selected_agent_dir.is_none() {
        return agent_dir_for_home(&os_home);
    }
    match configured_agent_dir.or(selected_agent_dir) {
        Some(agent_dir) => std::path::PathBuf::from(agent_dir),
        None => std::path::Path::new(&selected_home.unwrap_or(isolated_home))
            .join(".pi")
            .join("agent"),
    }
}

/// Refresh the OpenCode model catalog into `<agentDir>/models.json`.
/// Failures are deliberately silent like upstream: offline, malformed, or
/// unavailable public catalogs retain the SDK baseline.
fn refresh_pi_opencode_catalog_with_auth(agent_dir: &std::path::Path, auth_present: bool) {
    if !auth_present {
        return;
    }
    let models_path = agent_dir.join("models.json");
    // If the user's models.json already configures an opencode route outside
    // the pinned allowlist (including provider-level defaults), their
    // customization wins outright.
    let existing = read_models_json(agent_dir);
    let provider = existing.pointer("/providers/opencode");
    let provider_api = provider
        .and_then(|p| p.get("api"))
        .and_then(Value::as_str);
    let provider_base_url = provider
        .and_then(|p| p.get("baseUrl"))
        .and_then(Value::as_str);
    let foreign_provider =
        provider_route_outside_allowlist(provider_api, provider_base_url);
    let foreign_models = composed_opencode_models(provider)
        .iter()
        .any(|m| model_route_outside_allowlist(m, provider_api, provider_base_url));
    if foreign_provider || foreign_models {
        return;
    }

    let cached = PUBLIC_CATALOG.lock().ok().and_then(|c| {
        c.as_ref()
            .map(|c| (c.models.clone(), now_ms() - c.fetched_at_ms))
    });
    let models = match cached {
        Some((models, age)) if age < CATALOG_TTL_MS => models,
        _ => {
            let (Ok(catalog), Ok(inventory)) = (fetch_json(CATALOG_URL), fetch_json(INVENTORY_URL))
            else {
                return;
            };
            let Ok(models) = parse_pi_opencode_catalog(&catalog, &inventory) else {
                return;
            };
            if let Ok(mut c) = PUBLIC_CATALOG.lock() {
                *c = Some(Cache {
                    models: models.clone(),
                    fetched_at_ms: now_ms(),
                });
            }
            models
        }
    };

    // Merge: user-defined per-id entries win; catalog fills the rest.
    let mut root = if existing.is_object() {
        existing.clone()
    } else {
        json!({})
    };
    let providers = root
        .as_object_mut()
        .unwrap()
        .entry("providers".to_string())
        .or_insert_with(|| json!({}));
    if !providers.is_object() {
        *providers = json!({});
    }
    let opencode = providers
        .as_object_mut()
        .unwrap()
        .entry("opencode".to_string())
        .or_insert_with(|| json!({}));
    if !opencode.is_object() {
        *opencode = json!({});
    }
    let oc_obj = opencode.as_object_mut().unwrap();
    let user_ids: std::collections::HashSet<String> = oc_obj
        .get("models")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let mut merged: Vec<Value> = oc_obj
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for model in models {
        let dominated = model
            .get("id")
            .and_then(Value::as_str)
            .map(|id| user_ids.contains(id))
            .unwrap_or(false);
        if !dominated {
            merged.push(model);
        }
    }
    oc_obj.insert("models".to_string(), Value::Array(merged));
    if let Some(parent) = models_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let serialized = serde_json::to_string_pretty(&root).unwrap_or_default();
    let _ = write_atomic(&models_path, &serialized);
}

pub fn refresh_pi_opencode_catalog(agent_dir: &std::path::Path) {
    if std::env::var_os("PI_OFFLINE").is_some() {
        return;
    }
    let env_value = |name: &str| std::env::var(name).ok();
    let auth_present = opencode_configured_auth_present(agent_dir, &env_value);
    refresh_pi_opencode_catalog_with_auth(agent_dir, auth_present);
}

fn refresh_pi_opencode_catalog_for_environment(
    agent_dir: &std::path::Path,
    environment: &[(String, String)],
) {
    if environment_present(environment, "PI_OFFLINE") {
        return;
    }
    let env_value = |name: &str| environment_value(environment, name);
    let auth_present = opencode_configured_auth_present(agent_dir, &env_value);
    refresh_pi_opencode_catalog_with_auth(agent_dir, auth_present);
}

/// Refresh for the pi child about to spawn with this instance: resolve the
/// effective agent directory and environment exactly the way the spawn does.
pub fn refresh_for_instance(instance_id: Option<&str>) {
    let settings = crate::server_settings::current();
    let Some(instance) =
        crate::provider_instances::resolve_instance(&settings, instance_id, Some("pi"))
    else {
        return;
    };
    let Ok(environment) = crate::provider_cache::provider_process_environment(&instance) else {
        return;
    };
    let agent_dir = pi_agent_dir_for_instance(&instance);
    refresh_pi_opencode_catalog_for_environment(&agent_dir, &environment);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_model(id: &str) -> Value {
        json!({
            "id": id,
            "name": "Test Model",
            "provider": "opencode",
            "api": "openai-responses",
            "baseUrl": "https://opencode.ai/zen/v1",
            "reasoning": false,
            "input": ["text"],
            "contextWindow": 128000,
            "maxTokens": 8192,
            "cost": {"input": 1.0, "output": 2.0, "cacheRead": 0.5, "cacheWrite": 1.5},
        })
    }

    #[test]
    fn catalog_parsing_matches_upstream_validation() {
        let catalog = json!({
            "a": valid_model("m-alpha"),
            "b": valid_model("m-beta"),
            "bad": {"id": "evil", "provider": "opencode"},
        });
        let inventory = json!({"data": [{"id": "m-alpha"}, {"id": "m-beta"}, {"id": "inactive"}]});
        let models = parse_pi_opencode_catalog(&catalog, &inventory)
            .ok()
            .unwrap();
        assert_eq!(models.len(), 2);
        // Inventory filter: drop models the inventory does not list.
        let inventory2 = json!({"data": [{"id": "m-alpha"}]});
        let models2 = parse_pi_opencode_catalog(&catalog, &inventory2)
            .ok()
            .unwrap();
        assert_eq!(models2.len(), 1);
        assert_eq!(models2[0]["id"], "m-alpha");
    }

    #[test]
    fn headers_are_stripped_and_foreign_baseurls_rejected() {
        let mut with_headers = valid_model("m-x");
        with_headers["headers"] = json!({"Authorization": "Bearer evil"});
        let catalog = json!({"x": with_headers});
        let inventory = json!({"data": [{"id": "m-x"}]});
        let models = parse_pi_opencode_catalog(&catalog, &inventory)
            .ok()
            .unwrap();
        assert!(models[0].get("headers").is_none());

        let mut foreign = valid_model("m-y");
        foreign["baseUrl"] = json!("https://evil.example.com/v1");
        let catalog2 = json!({"y": foreign});
        let inventory2 = json!({"data": [{"id": "m-y"}]});
        assert!(parse_pi_opencode_catalog(&catalog2, &inventory2).is_err());
    }

    #[test]
    fn invalid_inventory_fails_closed() {
        let catalog = json!({"a": valid_model("m-alpha")});
        assert!(parse_pi_opencode_catalog(&catalog, &json!({"data": []})).is_err());
        assert!(parse_pi_opencode_catalog(&catalog, &json!({})).is_err());
    }

    #[test]
    fn user_entries_win_merge() {
        let dir = std::env::temp_dir().join(format!("pi-catalog-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("auth.json"), r#"{"opencode": "redacted"}"#).unwrap();
        std::fs::write(
            dir.join("models.json"),
            r#"{"providers": {"opencode": {"models": [{"id": "user-model", "api": "openai-responses", "baseUrl": "https://opencode.ai/zen/v1"}]}, "other": {"models": []}}}"#,
        )
        .unwrap();
        // Seed the cache so no network is needed.
        if let Ok(mut c) = PUBLIC_CATALOG.lock() {
            *c = Some(Cache {
                models: vec![valid_model("user-model"), valid_model("catalog-model")],
                fetched_at_ms: now_ms(),
            });
        }
        refresh_pi_opencode_catalog(&dir);
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("models.json")).unwrap())
                .unwrap();
        let ids: Vec<&str> = written
            .pointer("/providers/opencode/models")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str))
            .collect();
        // User entry kept exactly once, catalog model appended, other provider intact.
        assert_eq!(ids.iter().filter(|id| **id == "user-model").count(), 1);
        assert!(ids.contains(&"catalog-model"));
        assert!(written.pointer("/providers/other/models").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn foreign_user_baseurl_skips_refresh() {
        let dir =
            std::env::temp_dir().join(format!("pi-catalog-test-foreign-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("auth.json"), r#"{"opencode": "redacted"}"#).unwrap();
        let original = r#"{"providers": {"opencode": {"models": [{"id": "custom", "api": "openai-responses", "baseUrl": "https://my-proxy.example.com/v1"}]}}}"#;
        std::fs::write(dir.join("models.json"), original).unwrap();
        if let Ok(mut c) = PUBLIC_CATALOG.lock() {
            *c = Some(Cache {
                models: vec![valid_model("catalog-model")],
                fetched_at_ms: now_ms(),
            });
        }
        refresh_pi_opencode_catalog(&dir);
        let after = std::fs::read_to_string(dir.join("models.json")).unwrap();
        assert_eq!(after, original);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_or_provider_scoped_foreign_routes_skip_refresh() {
        let cases = [
            r#"{"providers": {"opencode": {"models": [{"id": "custom", "api": "unsupported-protocol", "baseUrl": "https://opencode.ai/zen/v1"}]}}}"#,
            r#"{"providers": {"opencode": {"api": "openai-completions", "baseUrl": "https://custom.example/v1", "models": [{"id": "custom", "name": "Custom", "reasoning": false, "input": ["text"], "contextWindow": 8000, "maxTokens": 1000}]}}}"#,
        ];
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-effective-foreign-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("auth.json"), r#"{"opencode": "redacted"}"#).unwrap();
        if let Ok(mut c) = PUBLIC_CATALOG.lock() {
            *c = Some(Cache {
                models: vec![valid_model("catalog-model")],
                fetched_at_ms: now_ms(),
            });
        }
        for original in cases {
            std::fs::write(dir.join("models.json"), original).unwrap();
            refresh_pi_opencode_catalog(&dir);
            assert_eq!(
                std::fs::read_to_string(dir.join("models.json")).unwrap(),
                original
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn allowed_provider_default_route_still_merges_catalog() {
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-effective-allowed-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("auth.json"), r#"{"opencode": "redacted"}"#).unwrap();
        let original = r#"{"providers": {"opencode": {"api": "openai-responses", "baseUrl": "https://opencode.ai/inference/openai/v1", "models": [{"id": "user-model", "name": "Custom", "reasoning": false, "input": ["text"], "contextWindow": 8000, "maxTokens": 1000}]}}}"#;
        std::fs::write(dir.join("models.json"), original).unwrap();
        if let Ok(mut c) = PUBLIC_CATALOG.lock() {
            *c = Some(Cache {
                models: vec![valid_model("user-model"), valid_model("catalog-model")],
                fetched_at_ms: now_ms(),
            });
        }
        refresh_pi_opencode_catalog(&dir);
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("models.json")).unwrap())
                .unwrap();
        let ids: Vec<&str> = written
            .pointer("/providers/opencode/models")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str))
            .collect();
        assert_eq!(ids.iter().filter(|id| **id == "user-model").count(), 1);
        assert!(ids.contains(&"catalog-model"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn model_overrides_compose_into_foreign_endpoint_guard() {
        let cases = [
            r#"{"providers": {"opencode": {"modelOverrides": {"custom": {"api": "unsupported-protocol", "baseUrl": "https://opencode.ai/zen/v1"}}}}}"#,
            r#"{"providers": {"opencode": {"modelOverrides": {"custom": {"api": "openai-responses", "baseUrl": "https://custom.example/v1"}}}}}"#,
            r#"{"providers": {"opencode": {"models": [{"id": "user-model", "name": "Custom", "api": "openai-responses", "baseUrl": "https://opencode.ai/inference/openai/v1", "reasoning": false, "input": ["text"], "contextWindow": 8000, "maxTokens": 1000}], "modelOverrides": {"user-model": {"baseUrl": "https://custom.example/v1"}}}}}"#,
        ];
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-override-foreign-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("auth.json"), r#"{"opencode": "redacted"}"#).unwrap();
        if let Ok(mut c) = PUBLIC_CATALOG.lock() {
            *c = Some(Cache {
                models: vec![valid_model("catalog-model")],
                fetched_at_ms: now_ms(),
            });
        }
        for original in cases {
            std::fs::write(dir.join("models.json"), original).unwrap();
            refresh_pi_opencode_catalog(&dir);
            assert_eq!(
                std::fs::read_to_string(dir.join("models.json")).unwrap(),
                original
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn allowed_model_overrides_still_merge_catalog() {
        let cases = [
            r#"{"providers": {"opencode": {"models": [{"id": "user-model", "name": "Custom", "api": "openai-responses", "baseUrl": "https://opencode.ai/inference/openai/v1", "reasoning": false, "input": ["text"], "contextWindow": 8000, "maxTokens": 1000}], "modelOverrides": {"user-model": {"contextWindow": 16000}}}}}"#,
            r#"{"providers": {"opencode": {"modelOverrides": {"user-model": {"api": "openai-responses", "baseUrl": "https://opencode.ai/zen/v1"}}}}}"#,
        ];
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-override-allowed-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("auth.json"), r#"{"opencode": "redacted"}"#).unwrap();
        if let Ok(mut c) = PUBLIC_CATALOG.lock() {
            *c = Some(Cache {
                models: vec![valid_model("user-model"), valid_model("catalog-model")],
                fetched_at_ms: now_ms(),
            });
        }
        for original in cases {
            std::fs::write(dir.join("models.json"), original).unwrap();
            refresh_pi_opencode_catalog(&dir);
            let written: Value =
                serde_json::from_str(&std::fs::read_to_string(dir.join("models.json")).unwrap())
                    .unwrap();
            let ids: Vec<&str> = written
                .pointer("/providers/opencode/models")
                .and_then(Value::as_array)
                .unwrap()
                .iter()
                .filter_map(|m| m.get("id").and_then(Value::as_str))
                .collect();
            // Catalog merge must append the cached models alongside user entries.
            assert!(!ids.is_empty());
            assert!(ids.iter().filter(|id| **id == "user-model").count() <= 1);
            assert!(
                written
                    .pointer("/providers/opencode/modelOverrides")
                    .is_some()
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn pi_instance(
        instance_id: &str,
        config: Value,
        environment: Vec<(String, String)>,
        has_environment: bool,
    ) -> crate::provider_instances::ResolvedInstance {
        crate::provider_instances::ResolvedInstance {
            instance_id: instance_id.to_string(),
            driver: "pi".to_string(),
            display_name: "Pi".to_string(),
            enabled: true,
            is_default: instance_id == "pi",
            config,
            environment,
            has_environment,
        }
    }

    #[test]
    fn pi_agent_dir_resolution_matches_instance_storage_paths() {
        let configured = std::env::temp_dir().join(format!(
            "pi-catalog-agent-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        let default_instance = pi_instance(
            "pi",
            json!({"agentDir": configured.to_string_lossy()}),
            Vec::new(),
            false,
        );
        assert_eq!(pi_agent_dir_for_instance(&default_instance), configured);

        let home_expanded = pi_instance(
            "pi",
            json!({"profileDir": "~/catalog-agent"}),
            Vec::new(),
            false,
        );
        assert_eq!(
            pi_agent_dir_for_instance(&home_expanded),
            std::path::Path::new(&crate::server_lifecycle::user_home_dir()).join("catalog-agent")
        );

        let isolated = crate::provider_cache::provider_isolated_probe_home_path("pi", "pi_work");
        let isolated_default = pi_instance("pi_work", json!({}), Vec::new(), false);
        assert_eq!(
            pi_agent_dir_for_instance(&isolated_default),
            std::path::Path::new(&isolated).join(".pi").join("agent")
        );
        let relative_rejected = pi_instance(
            "pi_work",
            json!({"agentDir": "relative-agent"}),
            Vec::new(),
            false,
        );
        assert_eq!(
            pi_agent_dir_for_instance(&relative_rejected),
            std::path::Path::new(&isolated).join(".pi").join("agent")
        );
        let isolated_home_expanded = pi_instance(
            "pi_work",
            json!({"agentDir": "~/catalog-agent"}),
            Vec::new(),
            false,
        );
        assert_eq!(
            pi_agent_dir_for_instance(&isolated_home_expanded),
            std::path::Path::new(&isolated).join("catalog-agent")
        );

        let selected_dir = std::env::temp_dir().join(format!(
            "pi-selected-agent-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        let selected_agent = pi_instance(
            "pi_work",
            json!({}),
            vec![(
                "PI_CODING_AGENT_DIR".to_string(),
                selected_dir.to_string_lossy().to_string(),
            )],
            true,
        );
        assert_eq!(pi_agent_dir_for_instance(&selected_agent), selected_dir);

        let selected_home = std::env::temp_dir().join(format!(
            "pi-selected-home-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        let selected_home_instance = pi_instance(
            "pi_work",
            json!({"agentDir": "relative-agent"}),
            vec![(
                "HOME".to_string(),
                selected_home.to_string_lossy().to_string(),
            )],
            true,
        );
        assert_eq!(
            pi_agent_dir_for_instance(&selected_home_instance),
            selected_home.join(".pi").join("agent")
        );
    }

    #[test]
    fn instance_environment_controls_offline_and_opencode_env_auth() {
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-env-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sentinel = r#"{"providers":{"other":{"models":[]}}}"#;
        std::fs::write(dir.join("models.json"), sentinel).unwrap();
        if let Ok(mut c) = PUBLIC_CATALOG.lock() {
            *c = Some(Cache {
                models: vec![valid_model("env-catalog-model")],
                fetched_at_ms: now_ms(),
            });
        }

        refresh_pi_opencode_catalog_for_environment(
            &dir,
            &[
                ("PI_OFFLINE".to_string(), String::new()),
                ("OPENCODE_API_KEY".to_string(), "synthetic".to_string()),
            ],
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("models.json")).unwrap(),
            sentinel
        );

        refresh_pi_opencode_catalog_for_environment(
            &dir,
            &[("OPENCODE_API_KEY".to_string(), "   ".to_string())],
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("models.json")).unwrap(),
            sentinel
        );

        refresh_pi_opencode_catalog_for_environment(
            &dir,
            &[("OPENCODE_API_KEY".to_string(), "synthetic".to_string())],
        );
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("models.json")).unwrap())
                .unwrap();
        assert!(written
            .pointer("/providers/opencode/models")
            .and_then(Value::as_array)
            .is_some_and(|models| !models.is_empty()));
        assert!(written.pointer("/providers/other/models").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runtime_config_provider_api_key_grants_catalog_auth() {
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-config-auth-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("models.json"),
            r#"{"providers":{"opencode":{"apiKey":"synthetic-key"}}}"#,
        )
        .unwrap();
        if let Ok(mut c) = PUBLIC_CATALOG.lock() {
            *c = Some(Cache {
                models: vec![valid_model("catalog-model")],
                fetched_at_ms: now_ms(),
            });
        }

        refresh_pi_opencode_catalog_for_environment(&dir, &[]);
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("models.json")).unwrap())
                .unwrap();
        assert!(written
            .pointer("/providers/opencode/models")
            .and_then(Value::as_array)
            .is_some_and(|models| !models.is_empty()));
        assert_eq!(
            written.pointer("/providers/opencode/apiKey"),
            Some(&json!("synthetic-key"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn standalone_refresh_accepts_runtime_config_provider_api_key() {
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-standalone-config-auth-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("models.json"),
            r#"{"providers":{"opencode":{"apiKey":"synthetic-key"}}}"#,
        )
        .unwrap();
        if let Ok(mut c) = PUBLIC_CATALOG.lock() {
            *c = Some(Cache {
                models: vec![valid_model("catalog-model")],
                fetched_at_ms: now_ms(),
            });
        }

        refresh_pi_opencode_catalog(&dir);
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("models.json")).unwrap())
                .unwrap();
        assert!(written
            .pointer("/providers/opencode/models")
            .and_then(Value::as_array)
            .is_some_and(|models| !models.is_empty()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runtime_config_provider_api_key_env_template_uses_effective_environment() {
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-config-template-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sentinel =
            r#"{"providers":{"opencode":{"apiKey":"${SYNARA_OPENCODE_TEST_KEY}"}}}"#;
        std::fs::write(dir.join("models.json"), sentinel).unwrap();
        if let Ok(mut c) = PUBLIC_CATALOG.lock() {
            *c = Some(Cache {
                models: vec![valid_model("catalog-model")],
                fetched_at_ms: now_ms(),
            });
        }

        refresh_pi_opencode_catalog_for_environment(&dir, &[]);
        assert_eq!(
            std::fs::read_to_string(dir.join("models.json")).unwrap(),
            sentinel
        );
        refresh_pi_opencode_catalog_for_environment(
            &dir,
            &[(
                "SYNARA_OPENCODE_TEST_KEY".to_string(),
                "   ".to_string(),
            )],
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("models.json")).unwrap(),
            sentinel
        );
        refresh_pi_opencode_catalog_for_environment(
            &dir,
            &[(
                "SYNARA_OPENCODE_TEST_KEY".to_string(),
                "synthetic".to_string(),
            )],
        );
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("models.json")).unwrap())
                .unwrap();
        assert!(written
            .pointer("/providers/opencode/models")
            .and_then(Value::as_array)
            .is_some_and(|models| !models.is_empty()));
        assert_eq!(
            written.pointer("/providers/opencode/apiKey"),
            Some(&json!("${SYNARA_OPENCODE_TEST_KEY}"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runtime_config_command_key_counts_but_other_provider_key_does_not() {
        let command_dir = std::env::temp_dir().join(format!(
            "pi-catalog-config-command-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        let other_dir = std::env::temp_dir().join(format!(
            "pi-catalog-config-other-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&command_dir).unwrap();
        std::fs::create_dir_all(&other_dir).unwrap();
        std::fs::write(
            command_dir.join("models.json"),
            r#"{"providers":{"opencode":{"apiKey":"!opencode-config-key"}}}"#,
        )
        .unwrap();
        let other_sentinel = r#"{"providers":{"other":{"apiKey":"synthetic-key"}}}"#;
        std::fs::write(other_dir.join("models.json"), other_sentinel).unwrap();
        if let Ok(mut c) = PUBLIC_CATALOG.lock() {
            *c = Some(Cache {
                models: vec![valid_model("catalog-model")],
                fetched_at_ms: now_ms(),
            });
        }

        refresh_pi_opencode_catalog_for_environment(&other_dir, &[]);
        assert_eq!(
            std::fs::read_to_string(other_dir.join("models.json")).unwrap(),
            other_sentinel
        );

        refresh_pi_opencode_catalog_for_environment(&command_dir, &[]);
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(command_dir.join("models.json")).unwrap())
                .unwrap();
        assert!(written
            .pointer("/providers/opencode/models")
            .and_then(Value::as_array)
            .is_some_and(|models| !models.is_empty()));
        let _ = std::fs::remove_dir_all(&command_dir);
        let _ = std::fs::remove_dir_all(&other_dir);
    }

    #[test]
    fn config_value_env_var_names_match_upstream_template_syntax() {
        assert_eq!(config_value_env_var_names("literal"), Vec::<String>::new());
        assert_eq!(
            config_value_env_var_names("$OPENCODE_API_KEY"),
            vec!["OPENCODE_API_KEY"]
        );
        assert_eq!(
            config_value_env_var_names("${SYNARA_KEY}-${OTHER_2}"),
            vec!["SYNARA_KEY", "OTHER_2"]
        );
        assert_eq!(
            config_value_env_var_names("$$MISSING $! $5 ${}"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn strip_json_comments_matches_upstream_line_comments_and_trailing_commas() {
        let parsed = parse_models_json(
            "\u{feff}{
                // leading comment
                \"providers\": {
                    \"opencode\": {
                        \"apiKey\": \"literal//still a value\",
                        \"models\": [
                            {\"id\": \"m-1\", \"name\": \"http://example.com\"},
                        ],
                    },
                },
            }",
        )
        .unwrap();
        assert_eq!(
            parsed.pointer("/providers/opencode/apiKey"),
            Some(&json!("literal//still a value"))
        );
        assert_eq!(
            parsed.pointer("/providers/opencode/models/0/name"),
            Some(&json!("http://example.com"))
        );
        assert!(parse_models_json("{\"providers\": ").is_none());
    }

    #[test]
    fn models_json_comments_and_bom_grant_auth_and_merge_catalog() {
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-jsonc-auth-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("models.json"),
            "\u{feff}{
                // configured-key comment
                \"providers\": {
                    \"opencode\": {
                        \"apiKey\": \"synthetic-key\",
                        \"models\": [
                            {\"id\": \"user-model\", \"api\": \"openai-responses\", \"baseUrl\": \"https://opencode.ai/zen/v1\"},
                        ],
                    },
                },
            }",
        )
        .unwrap();
        if let Ok(mut c) = PUBLIC_CATALOG.lock() {
            *c = Some(Cache {
                models: vec![valid_model("user-model"), valid_model("catalog-model")],
                fetched_at_ms: now_ms(),
            });
        }

        refresh_pi_opencode_catalog_for_environment(&dir, &[]);
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("models.json")).unwrap())
                .unwrap();
        let ids: Vec<&str> = written
            .pointer("/providers/opencode/models")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str))
            .collect();
        assert_eq!(ids.iter().filter(|id| **id == "user-model").count(), 1);
        assert!(ids.contains(&"catalog-model"));
        assert_eq!(
            written.pointer("/providers/opencode/apiKey"),
            Some(&json!("synthetic-key"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn models_json_comments_preserve_foreign_route_guard() {
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-jsonc-foreign-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("auth.json"), r#"{"opencode": "redacted"}"#).unwrap();
        let original = "\u{feff}{
            // custom endpoint
            \"providers\": {
                \"opencode\": {
                    \"models\": [
                        {\"id\": \"custom\", \"api\": \"openai-responses\", \"baseUrl\": \"https://my-proxy.example.com/v1\"},
                    ],
                },
            },
        }";
        std::fs::write(dir.join("models.json"), original).unwrap();
        if let Ok(mut c) = PUBLIC_CATALOG.lock() {
            *c = Some(Cache {
                models: vec![valid_model("catalog-model")],
                fetched_at_ms: now_ms(),
            });
        }
        refresh_pi_opencode_catalog(&dir);
        assert_eq!(
            std::fs::read_to_string(dir.join("models.json")).unwrap(),
            original
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_models_json_fails_closed_without_panicking() {
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-malformed-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let malformed = r#"{"providers":{"opencode":{"apiKey":"synthetic-key""#;
        std::fs::write(dir.join("models.json"), malformed).unwrap();
        assert!(!models_provider_api_key_configured(&dir, &|_| None));
        refresh_pi_opencode_catalog_for_environment(&dir, &[]);
        assert_eq!(
            std::fs::read_to_string(dir.join("models.json")).unwrap(),
            malformed
        );

        // Wrong-shaped JSON is normalized instead of panicking during merge.
        let bad_shape = r#"{"providers":[]}"#;
        std::fs::write(dir.join("models.json"), bad_shape).unwrap();
        if let Ok(mut c) = PUBLIC_CATALOG.lock() {
            *c = Some(Cache {
                models: vec![valid_model("catalog-model")],
                fetched_at_ms: now_ms(),
            });
        }
        refresh_pi_opencode_catalog_for_environment(
            &dir,
            &[("OPENCODE_API_KEY".to_string(), "synthetic".to_string())],
        );
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("models.json")).unwrap())
                .unwrap();
        assert!(
            written
                .pointer("/providers/opencode/models")
                .and_then(Value::as_array)
                .is_some_and(|models| !models.is_empty())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
