//! Provider instance resolution, ported from upstream
//! `shared/providerInstances.ts`. Server settings carry a `providerInstances`
//! map; each entry is an account boundary with its own driver, config, and
//! environment. Instance environments never include redacted values, and a
//! non-default instance forces an isolated provider home so credentials and
//! CLI state never mix across accounts.

use serde_json::{Value, json};

pub const BUILT_IN_PROVIDER_KINDS: &[&str] = &[
    "codex",
    "claudeAgent",
    "cursor",
    "copilot",
    "devin",
    "devinCloud",
    "antigravity",
    "grok",
    "droid",
    "opencode",
    "pi",
    "omp",
    "commandcode",
    "acp",
];

const UNRESOLVED_AUTOMATION_INSTANCE_PREFIX: &str = "synara_unresolved_automation_";

pub(crate) fn is_unresolved_automation_instance_id(id: &str) -> bool {
    id.starts_with(UNRESOLVED_AUTOMATION_INSTANCE_PREFIX)
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedInstance {
    pub instance_id: String,
    pub driver: String,
    pub display_name: String,
    pub enabled: bool,
    pub is_default: bool,
    pub config: Value,
    /// Materialized environment: redacted variables are never present.
    pub environment: Vec<(String, String)>,
    /// Whether the instance deliberately configures an environment boundary,
    /// including an empty environment or a profileDir-derived one.
    pub has_environment: bool,
}

fn display_name_for_instance(instance_id: &str, driver: &str, raw: &Value) -> String {
    if let Some(explicit) = raw
        .get("displayName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return explicit.to_string();
    }
    if instance_id == driver {
        return match driver {
            "claudeAgent" => "Claude".to_string(),
            "opencode" => "OpenCode".to_string(),
            other => {
                let mut chars = other.chars();
                match chars.next() {
                    Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                    None => other.to_string(),
                }
            }
        };
    }
    let spaced = instance_id
        .replace(['_', '-'], " ")
        .chars()
        .fold((String::new(), None::<char>), |(mut out, previous), ch| {
            if previous.is_some_and(|prior| prior.is_lowercase()) && ch.is_uppercase() {
                out.push(' ');
            }
            out.push(ch);
            (out, Some(ch))
        })
        .0;
    spaced
        .split_whitespace()
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn materialize_environment(raw: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(vars) = raw.get("environment").and_then(Value::as_array) {
        for var in vars {
            if var.get("valueRedacted").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let name = var.get("name").and_then(Value::as_str).unwrap_or("").trim();
            if name.is_empty() {
                continue;
            }
            if let Some(value) = var.get("value").and_then(Value::as_str) {
                out.push((name.to_string(), value.to_string()));
            }
        }
    }
    out
}

fn stable_slug_hash(value: &str) -> String {
    let mut hash = 0x811c9dc5u32;
    for unit in value.encode_utf16() {
        hash ^= u32::from(unit);
        hash = hash.wrapping_mul(0x01000193);
    }
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut encoded = Vec::new();
    let mut value = hash;
    while value > 0 {
        encoded.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    if encoded.is_empty() {
        encoded.push(b'0');
    }
    encoded.reverse();
    let encoded = String::from_utf8(encoded).unwrap_or_else(|_| "0".to_string());
    format!("{:0>7}", encoded)
}

fn slug_codex_account_id(account_id: &str) -> String {
    let mut slug = String::new();
    let mut last_separator = false;
    for ch in account_id.trim().chars() {
        let valid = ch.is_ascii_alphanumeric() || ch == '_' || ch == '-';
        if valid {
            slug.push(ch);
            last_separator = false;
        } else if !last_separator {
            slug.push('_');
            last_separator = true;
        }
    }
    while slug.contains("__") {
        slug = slug.replace("__", "_");
    }
    let slug = slug.trim_matches('_');
    if slug.is_empty() {
        "account".to_string()
    } else {
        slug.to_string()
    }
}

fn codex_account_instance_id(account_id: &str) -> String {
    const MAX_CHARS: usize = 64;
    const PREFIX: &str = "codex_";
    let normalized = account_id.trim();
    let slug = slug_codex_account_id(normalized);
    let raw = format!("{PREFIX}{slug}");
    if raw.len() <= MAX_CHARS && slug == normalized {
        return raw;
    }
    let hash = stable_slug_hash(normalized);
    let available = MAX_CHARS - PREFIX.len() - 1 - hash.len();
    let truncated = slug.chars().take(available).collect::<String>();
    format!("{PREFIX}{truncated}_{hash}")
}

fn trimmed_value<'a>(config: &'a Value, key: &str) -> Option<&'a str> {
    config
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn trimmed_value_or_empty<'a>(config: &'a Value, key: &str) -> &'a str {
    config
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
}

fn conflicts_with_derived_codex_account_identity(
    derived_driver: &str,
    derived_config: &Value,
    explicit_driver: &str,
    explicit: &Value,
) -> bool {
    if derived_driver != "codex" || trimmed_value(derived_config, "accountId").is_none() {
        return false;
    }
    if explicit_driver != "codex" {
        return true;
    }
    let explicit_config = explicit.get("config").filter(|config| config.is_object());
    if let Some(explicit_config) = explicit_config {
        for key in ["accountId", "homePath", "shadowHomePath"] {
            let Some(explicit_value) = explicit_config.get(key) else {
                continue;
            };
            let matches = explicit_value
                .as_str()
                .map(str::trim)
                .is_some_and(|value| value == trimmed_value_or_empty(derived_config, key));
            if !matches {
                return true;
            }
        }
    }
    explicit
        .get("environment")
        .and_then(Value::as_array)
        .is_some_and(|environment| !environment.is_empty())
}

/// Derive instances from the settings document, upstream
/// `deriveProviderInstances`: unresolved automation entries and unknown
/// drivers are skipped; `isDefault` holds when the instance id is the driver
/// name itself.
pub(crate) fn derive_instances(settings: &Value) -> Vec<ResolvedInstance> {
    // Upstream deriveProviderInstanceConfigMap always seeds every built-in
    // driver from the legacy `providers` section before overlaying explicit
    // providerInstances. Without those implicit defaults, a thread selecting a
    // provider with no explicit rows silently falls back to codex.
    let mut merged: std::collections::BTreeMap<String, (String, bool, Value, Value)> =
        std::collections::BTreeMap::new();
    for provider in BUILT_IN_PROVIDER_KINDS {
        let config = settings
            .get("providers")
            .and_then(|providers| providers.get(*provider))
            .filter(|config| config.is_object())
            .cloned()
            .unwrap_or(json!({}));
        let enabled = config.get("enabled").and_then(Value::as_bool) != Some(false);
        merged.insert(
            provider.to_string(),
            (
                provider.to_string(),
                enabled,
                config.clone(),
                json!({
                    "driver": provider,
                    "enabled": enabled,
                    "config": config,
                }),
            ),
        );
    }

    // Upstream derives legacy Codex accounts into deterministic provider
    // instances before explicit rows overlay them. Blank account homes stay
    // blank so isolation does not mistake them for the shared default home.
    if let Some(codex) = settings
        .get("providers")
        .and_then(|providers| providers.get("codex"))
        .filter(|codex| codex.is_object())
    {
        let codex_enabled = codex.get("enabled").and_then(Value::as_bool) != Some(false);
        let binary_path = codex
            .get("binaryPath")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let custom_models = codex
            .get("customModels")
            .filter(|models| models.is_array())
            .cloned()
            .unwrap_or(json!([]));
        if let Some(accounts) = codex.get("accounts").and_then(Value::as_array) {
            for account in accounts {
                let account_id = account
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if account_id.is_empty() || account_id == "default" {
                    continue;
                }
                let label = account
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|label| !label.is_empty())
                    .unwrap_or(&account_id)
                    .to_string();
                let home_path = account
                    .get("homePath")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let shadow_home_path = account
                    .get("shadowHomePath")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let config = json!({
                    "binaryPath": binary_path.clone(),
                    "homePath": home_path,
                    "shadowHomePath": shadow_home_path,
                    "accountId": account_id.clone(),
                    "customModels": custom_models.clone(),
                });
                merged.insert(
                    codex_account_instance_id(&account_id),
                    (
                        "codex".to_string(),
                        codex_enabled,
                        config.clone(),
                        json!({
                            "driver": "codex",
                            "displayName": label,
                            "enabled": codex_enabled,
                            "config": config,
                        }),
                    ),
                );
            }
        }
    }

    if let Some(map) = settings.get("providerInstances").and_then(Value::as_object) {
        for (instance_id, raw) in map {
            if is_unresolved_automation_instance_id(instance_id) {
                merged.remove(instance_id);
                continue;
            }
            let driver = raw.get("driver").and_then(Value::as_str).unwrap_or("");
            if !BUILT_IN_PROVIDER_KINDS.contains(&driver) {
                merged.remove(instance_id);
                continue;
            }
            if BUILT_IN_PROVIDER_KINDS.contains(&instance_id.as_str()) && instance_id != driver {
                // Canonical built-in ids are routing authorities and cannot be
                // retargeted to another provider's runtime.
                continue;
            }
            let explicit_config = raw
                .get("config")
                .filter(|config| config.is_object())
                .cloned()
                .unwrap_or(json!({}));
            if let Some((derived_driver, _, derived_config, _)) = merged.get(instance_id) {
                if conflicts_with_derived_codex_account_identity(
                    derived_driver,
                    derived_config,
                    driver,
                    raw,
                ) {
                    merged.remove(instance_id);
                    continue;
                }
            }
            let (config, _derived_enabled, merged_raw) = match merged.get(instance_id) {
                Some((derived_driver, derived_enabled, derived_config, derived_raw))
                    if derived_driver == driver =>
                {
                    // Explicit rows merge key-by-key over derived built-in config,
                    // so sparse rows (for example customModels only) keep live
                    // launch settings such as homes and binary paths.
                    let mut config = derived_config.clone();
                    if let (Some(target), Some(overlay)) =
                        (config.as_object_mut(), explicit_config.as_object())
                    {
                        for (key, value) in overlay {
                            target.insert(key.clone(), value.clone());
                        }
                    }
                    let mut merged_raw = derived_raw.clone();
                    if let (Some(target), Some(overlay)) =
                        (merged_raw.as_object_mut(), raw.as_object())
                    {
                        for (key, value) in overlay {
                            target.insert(key.clone(), value.clone());
                        }
                        target.insert("config".to_string(), config.clone());
                    }
                    (config, *derived_enabled, merged_raw)
                }
                _ => (explicit_config, true, raw.clone()),
            };
            let enabled = merged_raw.get("enabled").and_then(Value::as_bool) != Some(false)
                && config.get("enabled").and_then(Value::as_bool) != Some(false);
            merged.insert(
                instance_id.clone(),
                (driver.to_string(), enabled, config, merged_raw),
            );
        }
    }
    // The canonical `acp` row is only a template for user-registered agents:
    // with no configured command it must not surface as a bare disabled
    // provider. Explicit custom `driver: "acp"` instances remain available.
    let acp_template_explicit = settings
        .get("providerInstances")
        .and_then(Value::as_object)
        .is_some_and(|map| map.contains_key("acp"));
    let acp_template_enabled = settings
        .get("providers")
        .and_then(|providers| providers.get("acp"))
        .and_then(|config| config.get("enabled"))
        .and_then(Value::as_bool)
        == Some(true);
    if !acp_template_enabled && !acp_template_explicit {
        merged.remove("acp");
    }

    let mut out = Vec::new();
    for (instance_id, (driver, enabled, config, raw)) in merged {
        let has_environment = raw.get("environment").and_then(Value::as_array).is_some()
            || trim_config(&config, "profileDir").is_some();
        let display_name = display_name_for_instance(&instance_id, &driver, &raw);
        out.push(ResolvedInstance {
            is_default: instance_id == driver,
            display_name,
            environment: materialize_environment(&raw),
            has_environment,
            instance_id,
            driver,
            enabled,
            config,
        });
    }
    out
}

/// Resolve one instance, upstream `resolveProviderInstance`: explicit id wins
/// (optionally constrained by driver), otherwise the provider default, then
/// any default-flagged instance of the driver, then codex, then the first.
pub(crate) fn resolve_instance(
    settings: &Value,
    instance_id: Option<&str>,
    provider: Option<&str>,
) -> Option<ResolvedInstance> {
    if instance_id.map(is_unresolved_automation_instance_id) == Some(true) {
        return None;
    }
    let instances = derive_instances(settings);
    if let Some(id) = instance_id {
        return instances
            .into_iter()
            .find(|i| i.instance_id == id && provider.map(|p| p == i.driver).unwrap_or(true));
    }
    let requested = provider.unwrap_or("codex");
    instances
        .iter()
        .find(|i| i.instance_id == requested)
        .or_else(|| {
            instances
                .iter()
                .find(|i| i.driver == requested && i.is_default)
        })
        .or_else(|| instances.iter().find(|i| i.instance_id == "codex"))
        .or_else(|| instances.first())
        .cloned()
}

/// Resolve the discovery target exactly like upstream
/// `ProviderDiscoveryService.resolveDiscoveryInput`: explicit instance ids are
/// routing authorities, while an omitted id uses the provider default before
/// the usual fallback chain.
pub(crate) fn resolve_discovery_instance(
    settings: &Value,
    provider: &str,
    instance_id: Option<&str>,
) -> Result<ResolvedInstance, String> {
    let instance = resolve_instance(settings, instance_id, Some(provider)).ok_or_else(|| {
        format!(
            "Unknown provider instance '{}'.",
            instance_id.unwrap_or(provider)
        )
    })?;
    if instance.driver != provider {
        return Err(format!(
            "Requested provider '{provider}' does not match provider instance '{}' driver '{}'.",
            instance.instance_id, instance.driver
        ));
    }
    Ok(instance)
}

/// Environment keys a profile directory implies per provider, upstream
/// `providerProfileDirectoryEnvironment`.
pub(crate) fn profile_directory_environment(
    driver: &str,
    profile_dir: &str,
) -> Vec<(String, String)> {
    if profile_dir.trim().is_empty() {
        return Vec::new();
    }
    if matches!(driver, "codex" | "claudeAgent" | "pi" | "omp") {
        return Vec::new();
    }
    let key = match driver {
        "cursor" => "CURSOR_CONFIG_DIR",
        "grok" => "GROK_HOME",
        _ => "HOME",
    };
    vec![(key.to_string(), profile_dir.to_string())]
}

fn trim_config(config: &Value, key: &str) -> Option<String> {
    config
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Start environment for one instance, the environment portion of upstream
/// `providerStartOptionsFromInstance`: instance variables first, then the
/// profile-directory mapping, then driver-specific keys (Claude config dir
/// and secure storage). Callers apply these after spawn sanitization so a
/// deliberate instance configuration always wins over ambient filtering.
pub(crate) fn instance_start_environment(instance: &ResolvedInstance) -> Vec<(String, String)> {
    let mut env = instance.environment.clone();
    if let Some(profile_dir) = trim_config(&instance.config, "profileDir") {
        env.extend(profile_directory_environment(
            &instance.driver,
            &profile_dir,
        ));
    }
    if instance.driver == "claudeAgent" {
        let config_dir = trim_config(&instance.config, "configDir")
            .or_else(|| trim_config(&instance.config, "profileDir"));
        if let Some(dir) = config_dir {
            env.push(("CLAUDE_CONFIG_DIR".to_string(), dir));
        }
        if let Some(dir) = trim_config(&instance.config, "secureStorageDir") {
            env.push(("CLAUDE_SECURESTORAGE_CONFIG_DIR".to_string(), dir));
        }
    }
    env
}

/// Stable fingerprint of the environment portion of the instance start
/// options. Keys collide case-insensitively on Windows just like the child
/// environment does, and explicitly empty boundaries remain distinct from an
/// absent boundary. The digest lets launch reuse notice credential edits
/// without storing those values in process keys.
pub(crate) fn instance_start_environment_fingerprint(instance: &ResolvedInstance) -> String {
    let mut entries = std::collections::BTreeMap::new();
    for (key, value) in instance_start_environment(instance) {
        let key = if cfg!(windows) {
            key.to_uppercase()
        } else {
            key
        };
        entries.insert(key, value);
    }
    stable_digest(
        &json!({
            "boundary": instance.has_environment,
            "entries": entries,
        })
        .to_string(),
    )
}

fn stable_digest(text: &str) -> String {
    let digest = <sha2::Sha256 as sha2::Digest>::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn copy_config_string(fields: &mut serde_json::Map<String, Value>, config: &Value, key: &str) {
    if let Some(value) = trim_config(config, key) {
        fields.insert(key.to_string(), json!(value));
    }
}

/// Fingerprint of the resolved start options that own a native account or
/// process boundary. This mirrors the upstream continuation-input shape rather
/// than the whole settings row: behavior/display settings stay out, while
/// profile directories take the driver-specific form they have in start
/// options. Secret values contribute only as digests.
pub(crate) fn instance_launch_options_fingerprint(instance: &ResolvedInstance) -> String {
    let mut fields = serde_json::Map::new();
    fields.insert(
        "environment".to_string(),
        json!(instance_start_environment_fingerprint(instance)),
    );
    match instance.driver.as_str() {
        "cursor" => {
            copy_config_string(&mut fields, &instance.config, "apiEndpoint");
        }
        "opencode" => {
            copy_config_string(&mut fields, &instance.config, "serverUrl");
            if let Some(password) = trim_config(&instance.config, "serverPassword") {
                fields.insert("serverPassword".to_string(), json!(stable_digest(&password)));
            }
            if instance.config.get("experimentalWebSockets").and_then(Value::as_bool) == Some(true)
            {
                fields.insert("experimentalWebSockets".to_string(), json!(true));
            }
        }
        "pi" | "omp" => {
            let agent_dir = trim_config(&instance.config, "agentDir")
                .or_else(|| trim_config(&instance.config, "profileDir"));
            if let Some(agent_dir) = agent_dir {
                fields.insert("agentDir".to_string(), json!(agent_dir));
            }
        }
        "codex" => {
            let home_path = trim_config(&instance.config, "homePath")
                .or_else(|| trim_config(&instance.config, "profileDir"));
            if let Some(home_path) = home_path {
                fields.insert("homePath".to_string(), json!(home_path));
            }
            copy_config_string(&mut fields, &instance.config, "shadowHomePath");
            let account_id = trim_config(&instance.config, "accountId").or_else(|| {
                if instance.is_default
                    || trim_config(&instance.config, "shadowHomePath").is_some()
                {
                    None
                } else {
                    Some(instance.instance_id.clone())
                }
            });
            if let Some(account_id) = account_id {
                fields.insert("accountId".to_string(), json!(account_id));
            }
        }
        "claudeAgent" => {
            copy_config_string(&mut fields, &instance.config, "homePath");
        }
        "acp" => {
            copy_config_string(&mut fields, &instance.config, "command");
            let args = instance
                .config
                .get("args")
                .and_then(Value::as_array)
                .map(|args| {
                    args.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_else(|| vec!["acp".to_string()]);
            fields.insert("args".to_string(), json!(args));
        }
        _ => {}
    }
    stable_digest(&Value::Object(fields).to_string())
}

/// Home path override for drivers that carry one (codex `homePath` falling
/// back to `profileDir`, claude `homePath`). When a non-default instance has
/// no explicit home, the caller must force the isolated instance home so
/// accounts never share CLI state.
pub(crate) fn instance_home_path(instance: &ResolvedInstance) -> Option<String> {
    match instance.driver.as_str() {
        "codex" => trim_config(&instance.config, "homePath")
            .or_else(|| trim_config(&instance.config, "profileDir")),
        _ => trim_config(&instance.config, "homePath"),
    }
}

fn canonical_child_environment_key(key: &str) -> String {
    if cfg!(windows) {
        key.to_uppercase()
    } else {
        key.to_string()
    }
}

fn upsert_child_environment(
    environment: &mut Vec<(String, String)>,
    key: &str,
    value: String,
) {
    let key = canonical_child_environment_key(key);
    if let Some((name, existing)) = environment
        .iter_mut()
        .find(|(name, _)| canonical_child_environment_key(name) == key)
    {
        *name = key;
        *existing = value;
    } else {
        environment.push((key, value));
    }
}

/// Exact child environment for an instance-aware process boundary. This is
/// the value-form counterpart of `apply_instance_environment_for`: provider
/// credentials stay filtered, deliberate instance values overlay the parent,
/// and Windows aliases collapse before executable resolution.
pub(crate) fn instance_child_environment(
    driver: &str,
    instance_id: Option<&str>,
) -> Vec<(String, String)> {
    let mut environment = Vec::new();
    for (key, value) in crate::provider_env::sanitized_provider_environment() {
        upsert_child_environment(&mut environment, &key, value);
    }
    let settings = crate::server_settings::current();
    if let Some(instance) = resolve_instance(&settings, instance_id, Some(driver)) {
        for (key, value) in instance_start_environment(&instance) {
            upsert_child_environment(&mut environment, &key, value);
        }
    }
    environment
}

/// Resolve the default instance for a driver and apply its start environment
/// to a child command, after spawn sanitization. Driver-specific home
/// isolation beyond environment configuration stays in the owning runner.
pub(crate) fn apply_instance_environment(command: &mut std::process::Command, driver: &str) {
    apply_instance_environment_for(command, driver, None);
}

/// Instance-id-aware variant: the thread's model selection carries the
/// account when one was chosen, upstream modelSelection.instanceId.
pub(crate) fn apply_instance_environment_for(
    command: &mut std::process::Command,
    driver: &str,
    instance_id: Option<&str>,
) {
    let settings = crate::server_settings::current();
    if let Some(instance) = resolve_instance(&settings, instance_id, Some(driver)) {
        for (key, value) in instance_start_environment(&instance) {
            command.env(key, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings_with(map: Value) -> Value {
        json!({ "providerInstances": map })
    }

    #[cfg(windows)]
    #[test]
    fn child_environment_overlay_collapses_windows_case_aliases() {
        let mut environment = vec![("Path".to_string(), "parent".to_string())];
        upsert_child_environment(&mut environment, "PATH", "child".to_string());
        assert_eq!(
            environment,
            vec![("PATH".to_string(), "child".to_string())]
        );
    }

    #[test]
    fn derive_skips_unknown_drivers_and_automation_entries() {
        let settings = settings_with(json!({
            "codex": { "driver": "codex" },
            "synara_unresolved_automation_codex": { "driver": "codex" },
            "mystery": { "driver": "notAProvider" },
        }));
        let instances = derive_instances(&settings);
        assert_eq!(instances.len(), BUILT_IN_PROVIDER_KINDS.len() - 1);
        let codex = instances
            .iter()
            .find(|instance| instance.instance_id == "codex")
            .unwrap();
        assert!(codex.is_default);
        assert!(
            !instances
                .iter()
                .any(|instance| instance.instance_id == "mystery")
        );
        assert!(
            !instances
                .iter()
                .any(|instance| instance.instance_id == "synara_unresolved_automation_codex")
        );
    }

    #[test]
    fn discovery_resolution_uses_provider_enablement_and_explicit_ids() {
        let settings = json!({"providers": {"codex": {"enabled": false}}});
        let resolved = resolve_discovery_instance(&settings, "codex", None).unwrap();
        assert_eq!(resolved.instance_id, "codex");
        assert!(!resolved.enabled);
        assert!(resolve_discovery_instance(&settings, "codex", Some("missing")).is_err());
    }

    #[test]
    fn redacted_environment_values_never_materialize() {
        let settings = settings_with(json!({
            "codex": { "driver": "codex", "environment": [
                { "name": "TOKEN", "value": "secret", "valueRedacted": true },
                { "name": "VISIBLE", "value": "yes" },
                { "name": "  ", "value": "skipped" },
            ]},
        }));
        let instances = derive_instances(&settings);
        let codex = instances
            .iter()
            .find(|instance| instance.instance_id == "codex")
            .unwrap();
        assert_eq!(
            codex.environment,
            vec![("VISIBLE".to_string(), "yes".to_string())]
        );
    }

    #[test]
    fn resolve_prefers_explicit_id_then_default() {
        let settings = settings_with(json!({
            "codex": { "driver": "codex" },
            "codex_work": { "driver": "codex" },
        }));
        let resolved = resolve_instance(&settings, Some("codex_work"), None).unwrap();
        assert_eq!(resolved.instance_id, "codex_work");
        assert!(!resolved.is_default);
        let fallback = resolve_instance(&settings, None, Some("codex")).unwrap();
        assert_eq!(fallback.instance_id, "codex");
    }

    #[test]
    fn legacy_codex_accounts_derive_deterministic_instances() {
        let settings = json!({
            "providers": {
                "codex": {
                    "enabled": true,
                    "binaryPath": "codex-custom",
                    "customModels": [{"slug": "legacy-model"}],
                    "accounts": [
                        {"id": "work", "label": "Work", "homePath": "", "shadowHomePath": ""},
                        {"id": "default", "label": "Skipped", "homePath": "", "shadowHomePath": ""}
                    ]
                }
            }
        });
        let resolved = resolve_instance(&settings, Some("codex_work"), Some("codex")).unwrap();
        assert_eq!(resolved.instance_id, "codex_work");
        assert!(!resolved.is_default);
        assert_eq!(resolved.config["accountId"], json!("work"));
        assert_eq!(resolved.config["binaryPath"], json!("codex-custom"));
        assert_eq!(resolved.config["homePath"], json!(""));
        assert_eq!(resolved.config["customModels"], json!([{"slug": "legacy-model"}]));
        assert!(resolve_instance(&settings, Some("codex_default"), Some("codex")).is_none());
    }

    #[test]
    fn sparse_explicit_codex_account_rows_merge_without_freezing_launch_config() {
        let settings = json!({
            "providers": {
                "codex": {
                    "enabled": true,
                    "binaryPath": "codex-live",
                    "customModels": [],
                    "accounts": [{"id": "work", "label": "Work", "homePath": "", "shadowHomePath": ""}]
                }
            },
            "providerInstances": {
                "codex_work": {"driver": "codex", "config": {"customModels": [{"slug": "override"}]}}
            }
        });
        let resolved = resolve_instance(&settings, Some("codex_work"), Some("codex")).unwrap();
        assert_eq!(resolved.config["binaryPath"], json!("codex-live"));
        assert_eq!(resolved.config["accountId"], json!("work"));
        assert_eq!(resolved.config["customModels"], json!([{"slug": "override"}]));
    }

    #[test]
    fn conflicting_explicit_codex_account_identity_fails_closed() {
        let base = json!({
            "enabled": true,
            "binaryPath": "codex",
            "customModels": [],
            "accounts": [{"id": "work", "label": "Work", "homePath": "", "shadowHomePath": ""}]
        });
        let mismatched_home = json!({
            "providers": {"codex": base.clone()},
            "providerInstances": {
                "codex_work": {"driver": "codex", "config": {"homePath": "C:/other"}}
            }
        });
        assert!(resolve_instance(&mismatched_home, Some("codex_work"), Some("codex")).is_none());

        let added_environment = json!({
            "providers": {"codex": base},
            "providerInstances": {
                "codex_work": {
                    "driver": "codex",
                    "config": {"accountId": "work", "homePath": "", "shadowHomePath": ""},
                    "environment": [{"name": "TOKEN", "value": "x"}]
                }
            }
        });
        assert!(resolve_instance(&added_environment, Some("codex_work"), Some("codex")).is_none());
    }

    #[test]
    fn acp_template_is_hidden_until_enabled_or_explicit() {
        let hidden = derive_instances(&settings_with(json!({})));
        assert!(!hidden.iter().any(|instance| instance.driver == "acp" && instance.is_default));
        let explicit = derive_instances(&settings_with(json!({
            "acp": {"driver": "acp", "config": {"command": "agent-cli"}},
        })));
        assert!(explicit.iter().any(|instance| instance.instance_id == "acp"));
    }

    #[test]
    fn generic_acp_instances_resolve_with_command_args() {
        let settings = settings_with(json!({
            "agent-work": {
                "driver": "acp",
                "config": {
                    "command": "agent-cli",
                    "args": ["acp", "--verbose"],
                    "modelConfigId": "model",
                    "effortConfigId": "thinking"
                }
            },
        }));
        let instance = resolve_instance(&settings, Some("agent-work"), Some("acp")).unwrap();
        assert_eq!(instance.driver, "acp");
        assert_eq!(instance.config["command"], json!("agent-cli"));
        assert_eq!(instance.config["args"], json!(["acp", "--verbose"]));
    }

    #[test]
    fn claude_config_dir_env_from_config() {
        let settings = settings_with(json!({
            "claude_work": { "driver": "claudeAgent", "config": { "configDir": "/tmp/work-claude" } },
        }));
        let instance = resolve_instance(&settings, Some("claude_work"), None).unwrap();
        let env = instance_start_environment(&instance);
        assert!(env.contains(&(
            "CLAUDE_CONFIG_DIR".to_string(),
            "/tmp/work-claude".to_string()
        )));
    }

    #[test]
    fn profile_dir_maps_per_driver() {
        assert_eq!(
            profile_directory_environment("cursor", "/p"),
            vec![("CURSOR_CONFIG_DIR".to_string(), "/p".to_string())]
        );
        assert_eq!(
            profile_directory_environment("grok", "/p"),
            vec![("GROK_HOME".to_string(), "/p".to_string())]
        );
        assert!(profile_directory_environment("codex", "/p").is_empty());
        assert!(profile_directory_environment("pi", "/p").is_empty());
        assert!(profile_directory_environment("omp", "/p").is_empty());
        assert!(profile_directory_environment("codex", "").is_empty());
    }

    fn fingerprint_fixture(
        environment: Vec<(&str, &str)>,
        has_environment: bool,
    ) -> ResolvedInstance {
        ResolvedInstance {
            instance_id: "cursor-work".to_string(),
            driver: "cursor".to_string(),
            display_name: "Cursor Work".to_string(),
            enabled: true,
            is_default: false,
            config: json!({}),
            environment: environment
                .into_iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            has_environment,
        }
    }

    #[test]
    fn environment_fingerprint_is_order_independent_but_value_sensitive() {
        let first = fingerprint_fixture(vec![("A_KEY", "one"), ("B_KEY", "two")], true);
        let reordered = fingerprint_fixture(vec![("B_KEY", "two"), ("A_KEY", "one")], true);
        let changed = fingerprint_fixture(vec![("A_KEY", "changed"), ("B_KEY", "two")], true);
        assert_eq!(
            instance_start_environment_fingerprint(&first),
            instance_start_environment_fingerprint(&reordered)
        );
        assert_ne!(
            instance_start_environment_fingerprint(&first),
            instance_start_environment_fingerprint(&changed)
        );
    }

    #[test]
    fn environment_fingerprint_distinguishes_explicit_empty_boundary() {
        let absent = fingerprint_fixture(Vec::new(), false);
        let empty = fingerprint_fixture(Vec::new(), true);
        assert_ne!(
            instance_start_environment_fingerprint(&absent),
            instance_start_environment_fingerprint(&empty)
        );
    }

    #[cfg(windows)]
    #[test]
    fn environment_fingerprint_collides_windows_keys_case_insensitively() {
        let lower = fingerprint_fixture(vec![("path", "one")], true);
        let upper = fingerprint_fixture(vec![("PATH", "one")], true);
        assert_eq!(
            instance_start_environment_fingerprint(&lower),
            instance_start_environment_fingerprint(&upper)
        );
    }

    #[test]
    fn launch_options_fingerprint_tracks_account_boundaries() {
        let mut pi_a = fingerprint_fixture(Vec::new(), false);
        pi_a.driver = "pi".to_string();
        pi_a.config = json!({"profileDir": "/profiles/a", "binaryPath": "pi-alpha"});
        let mut pi_b = pi_a.clone();
        pi_b.config = json!({"profileDir": "/profiles/b", "binaryPath": "pi-alpha"});
        assert_ne!(
            instance_launch_options_fingerprint(&pi_a),
            instance_launch_options_fingerprint(&pi_b)
        );

        let mut opencode_a = fingerprint_fixture(Vec::new(), false);
        opencode_a.driver = "opencode".to_string();
        opencode_a.config = json!({"serverUrl": "http://localhost:1", "serverPassword": "one"});
        let mut opencode_b = opencode_a.clone();
        opencode_b.config = json!({"serverUrl": "http://localhost:1", "serverPassword": "two"});
        assert_ne!(
            instance_launch_options_fingerprint(&opencode_a),
            instance_launch_options_fingerprint(&opencode_b)
        );

        let mut display_changed = opencode_a.clone();
        display_changed.config = json!({
            "serverUrl": "http://localhost:1",
            "serverPassword": "one",
            "customModels": [{"slug": "display-only"}]
        });
        assert_eq!(
            instance_launch_options_fingerprint(&opencode_a),
            instance_launch_options_fingerprint(&display_changed)
        );

        let mut acp_a = fingerprint_fixture(Vec::new(), false);
        acp_a.driver = "acp".to_string();
        acp_a.config = json!({"command": "agent-cli", "args": ["acp", "--one"]});
        let mut acp_args_changed = acp_a.clone();
        acp_args_changed.config = json!({"command": "agent-cli", "args": ["acp", "--two"]});
        assert_ne!(
            instance_launch_options_fingerprint(&acp_a),
            instance_launch_options_fingerprint(&acp_args_changed)
        );
        let mut acp_default_args = acp_a.clone();
        acp_default_args.config = json!({"command": "agent-cli"});
        let mut acp_explicit_default_args = acp_a.clone();
        acp_explicit_default_args.config = json!({"command": "agent-cli", "args": ["acp"]});
        assert_eq!(
            instance_launch_options_fingerprint(&acp_default_args),
            instance_launch_options_fingerprint(&acp_explicit_default_args)
        );
        let mut acp_empty_args = acp_a.clone();
        acp_empty_args.config = json!({"command": "agent-cli", "args": []});
        assert_ne!(
            instance_launch_options_fingerprint(&acp_default_args),
            instance_launch_options_fingerprint(&acp_empty_args)
        );
    }
}
