//! Native account and launch identity binding for usage-limit recovery waits,
//! ported from upstream providerUsageRecoveryBindingKey and provider recovery
//! identity proofs. Only the final opaque SHA-256 fingerprint is returned;
//! credential, configuration, and environment values enter the hash in memory
//! and are never persisted or logged.

use base64::Engine as _;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const CODEX_RECOVERY_ENVIRONMENT_KEYS: &[&str] = &[
    "HOME",
    "USERPROFILE",
    "CODEX_HOME",
    "XDG_CONFIG_HOME",
    "OPENAI_BASE_URL",
    "OPENAI_API_BASE",
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "OPENAI_ORG_ID",
    "OPENAI_ORGANIZATION",
    "OPENAI_PROJECT_ID",
];

const CLAUDE_RECOVERY_ENVIRONMENT_KEYS: &[&str] = &[
    "HOME",
    "USERPROFILE",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_SECURESTORAGE_CONFIG_DIR",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_CUSTOM_HEADERS",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "AWS_PROFILE",
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
    "GOOGLE_CLOUD_PROJECT",
    "CLOUD_ML_REGION",
    "ANTHROPIC_VERTEX_PROJECT_ID",
    "ANTHROPIC_FOUNDRY_RESOURCE",
    "USE_LOCAL_OAUTH",
    "USE_STAGING_OAUTH",
    "CLAUDE_LOCAL_OAUTH_API_BASE",
    "CLAUDE_LOCAL_OAUTH_APPS_BASE",
    "CLAUDE_CODE_CUSTOM_OAUTH_URL",
];

const CLAUDE_RECOVERY_AUTH_OVERRIDES: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_UNIX_SOCKET",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CCR_OAUTH_TOKEN_FILE",
    "CLAUDE_CODE_REMOTE",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_GATEWAY",
    "CLAUDE_CODE_GATEWAY_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_CUSTOM_OAUTH_URL",
    "USE_LOCAL_OAUTH",
    "USE_STAGING_OAUTH",
    "CLAUDE_LOCAL_OAUTH_API_BASE",
    "CLAUDE_BG_AUTH_SNAPSHOT_PATH",
    "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
    "CLAUDE_CODE_HOST_CREDS_FILE",
    "CLAUDE_CODE_HOST_AUTH_ENV_VAR",
    "ANTHROPIC_PROFILE",
    "ANTHROPIC_FEDERATION_RULE_ID",
    "ANTHROPIC_ORGANIZATION_ID",
    "CLAUDE_CODE_SETTINGS_FILE",
    "CLAUDE_CODE_MANAGED_SETTINGS_PATH",
    "CLAUDE_CODE_REMOTE_SETTINGS_PATH",
];

const CLAUDE_DIRECT_CREDENTIAL_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
];

const CLAUDE_EXTERNAL_AUTH_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
];

const CLAUDE_GRANTED_CREDENTIAL_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "GOOGLE_APPLICATION_CREDENTIALS",
];

const INHERITED_NATIVE_CAPABILITY_KEYS: &[&str] = &[
    "BUN_OPTIONS",
    "ELECTRON_RUN_AS_NODE",
    "NODE_OPTIONS",
    "NODE_PATH",
    "NODE_REPL_SANDBOX_ALLOWED_UNIX_SOCKETS",
];

pub(crate) struct RecoveryBindingContext<'a> {
    pub settings: &'a Value,
    pub base_env: &'a [(String, String)],
    pub home_dir: &'a str,
    pub base_dir: &'a str,
    pub state_dir: &'a str,
    pub platform: &'a str,
}

struct DriverContext {
    env: Vec<(String, String)>,
    home_dir: String,
    isolate_credentials: bool,
    codex_binary_path: String,
    claude_binary_path: String,
    binary: String,
}

struct InstanceEnvironmentInput {
    selected_env: Vec<(String, String)>,
    selected_specified: bool,
}

fn platform_is_windows(platform: &str) -> bool {
    platform == "win32"
}

fn env_key_equal(platform: &str, left: &str, right: &str) -> bool {
    if platform_is_windows(platform) {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

fn env_get<'a>(platform: &str, env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter()
        .rev()
        .find(|(candidate, _)| env_key_equal(platform, candidate, key))
        .map(|(_, value)| value.as_str())
}

fn env_set(platform: &str, env: &mut Vec<(String, String)>, key: &str, value: String) {
    let key = if platform_is_windows(platform) {
        key.to_ascii_uppercase()
    } else {
        key.to_string()
    };
    if let Some((name, existing)) = env
        .iter_mut()
        .find(|(candidate, _)| env_key_equal(platform, candidate, &key))
    {
        *name = key;
        *existing = value;
    } else {
        env.push((key, value));
    }
}

fn env_remove(platform: &str, env: &mut Vec<(String, String)>, key: &str) {
    env.retain(|(candidate, _)| !env_key_equal(platform, candidate, key));
}

fn is_provider_account_home_env_key(key: &str) -> bool {
    key == "HOME"
        || key == "USERPROFILE"
        || key.ends_with("_DIR")
        || key.ends_with("_HOME")
        || key.ends_with("_PATH")
}

fn expand_selected_environment(
    platform: &str,
    entries: Vec<(String, String)>,
    home_dir: &str,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (key, value) in entries {
        let value = if is_provider_account_home_env_key(&key) {
            crate::claude_environment::expand_account_home_path(&value, home_dir)
        } else {
            value
        };
        env_set(platform, &mut out, &key, value);
    }
    out
}

fn fresh_selected_environment(
    context: &RecoveryBindingContext<'_>,
    instance: &crate::provider_instances::ResolvedInstance,
) -> InstanceEnvironmentInput {
    let selected_env = expand_selected_environment(
        context.platform,
        crate::provider_instances::instance_start_environment(instance),
        context.home_dir,
    );
    let selected_specified = instance.has_environment || !selected_env.is_empty();
    InstanceEnvironmentInput {
        selected_env,
        selected_specified,
    }
}

fn credential_key_matches(upper: &str) -> bool {
    crate::provider_env::PROVIDER_CREDENTIAL_KEYS
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(upper))
}

fn sanitize_provider_child_env(
    driver: &str,
    platform: &str,
    entries: &[(String, String)],
) -> Vec<(String, String)> {
    let mut env = Vec::new();
    for (key, value) in entries {
        let upper = key.trim().to_ascii_uppercase();
        if upper.starts_with("SYNARA_") {
            continue;
        }
        if INHERITED_NATIVE_CAPABILITY_KEYS.contains(&upper.as_str()) {
            continue;
        }
        if credential_key_matches(&upper)
            && driver == "claudeAgent"
            && !CLAUDE_GRANTED_CREDENTIAL_KEYS.contains(&upper.as_str())
        {
            continue;
        }
        env_set(platform, &mut env, key, value.clone());
    }
    env
}

fn trim_config_string(config: &Value, key: &str) -> Option<String> {
    config
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn expand_account_home(input: &str, home_dir: &str) -> String {
    crate::claude_environment::expand_account_home_path(input, home_dir)
}

fn nfc_normalized(value: &str) -> String {
    icu_normalizer::ComposingNormalizer::new_nfc()
        .normalize(value)
        .into_owned()
}

fn provider_settings_binary_path(settings: &Value, provider: &str, default: &str) -> String {
    settings
        .pointer(&format!("/providers/{provider}/binaryPath"))
        .and_then(Value::as_str)
        .map(|value| value.trim().to_string())
        .unwrap_or_else(|| default.to_string())
}

fn path_is_absolute(platform: &str, value: &str) -> bool {
    let windows_shape = || {
        let bytes = value.as_bytes();
        bytes.first().is_some_and(|byte| *byte == b'/' || *byte == b'\\')
            || (bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && (bytes[2] == b'/' || bytes[2] == b'\\'))
    };
    if platform_is_windows(platform) {
        return windows_shape();
    }
    if value.starts_with('/') {
        return true;
    }
    // Test seams exercise another provider platform against host-native fixture
    // paths; production always reports the host platform.
    cfg!(windows) && windows_shape()
}

fn normalized_location(platform: &str, path: &str) -> String {
    let mut text = path.trim().replace('\\', "/");
    while text.len() > 1 && text.ends_with('/') {
        text.pop();
    }
    if platform_is_windows(platform) {
        text.to_ascii_lowercase()
    } else {
        text
    }
}

fn paths_reference_same_location(platform: &str, left: &str, right: &str) -> bool {
    let left = normalized_location(platform, left);
    let right = normalized_location(platform, right);
    if left.is_empty() || right.is_empty() {
        return false;
    }
    if left == right {
        return true;
    }
    let left_path = Path::new(&left);
    let right_path = Path::new(&right);
    match (
        std::fs::canonicalize(left_path),
        std::fs::canonicalize(right_path),
    ) {
        (Ok(a), Ok(b)) => {
            normalized_location(platform, &a.to_string_lossy())
                == normalized_location(platform, &b.to_string_lossy())
        }
        _ => false,
    }
}

fn resolve_base_codex_home(
    platform: &str,
    env: &[(String, String)],
    home_dir: &str,
    explicit_home: Option<&str>,
) -> String {
    let candidate = explicit_home
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            env_get(platform, env, "CODEX_HOME")
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| {
            Path::new(home_dir)
                .join(".codex")
                .to_string_lossy()
                .into_owned()
        });
    expand_account_home(&candidate, home_dir)
}

fn codex_overlay_account_segment(
    account_id: &str,
    source_home: &str,
    shadow_home: Option<&str>,
) -> Option<String> {
    let account_id = account_id.trim();
    let has_account = !account_id.is_empty() && account_id != "default";
    if !has_account && shadow_home.is_none() {
        return None;
    }
    let label_source = if has_account { account_id } else { "shadow" };
    let mut label = String::new();
    let mut replacing = false;
    for ch in label_source.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            label.push(ch);
            replacing = false;
        } else if !replacing {
            label.push('-');
            replacing = true;
        }
    }
    let label: String = label.chars().take(32).collect();
    let label = if label.is_empty() {
        "codex".to_string()
    } else {
        label
    };
    let mut hasher = Sha256::new();
    hasher.update(account_id.as_bytes());
    hasher.update([0u8]);
    hasher.update(source_home.as_bytes());
    hasher.update([0u8]);
    hasher.update(shadow_home.unwrap_or("").as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Some(format!("{label}-{}", &hex[..12]))
}

fn build_codex_context(
    context: &RecoveryBindingContext<'_>,
    instance: &crate::provider_instances::ResolvedInstance,
) -> DriverContext {
    let selected = fresh_selected_environment(context, instance);
    let config = &instance.config;
    let home_path_raw = trim_config_string(config, "homePath")
        .or_else(|| trim_config_string(config, "profileDir"));
    let home_path = home_path_raw
        .as_deref()
        .map(|value| expand_account_home(value, context.home_dir));
    let shadow_raw = trim_config_string(config, "shadowHomePath");
    let shadow_home = shadow_raw
        .as_deref()
        .map(|value| expand_account_home(value, context.home_dir));
    let account_id = trim_config_string(config, "accountId").or_else(|| {
        if instance.is_default || shadow_raw.is_some() {
            None
        } else {
            Some(instance.instance_id.clone())
        }
    });
    let isolate_credentials = !instance.is_default
        || selected.selected_specified
        || home_path.is_some()
        || shadow_home.is_some()
        || account_id
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty());
    let mut env = context.base_env.to_vec();
    for (key, value) in &selected.selected_env {
        env_set(context.platform, &mut env, key, value.clone());
    }
    let needs_overlay_home = !instance.is_default
        || account_id
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        || shadow_home.is_some();
    let codex_home = if needs_overlay_home {
        let source_home = resolve_base_codex_home(
            context.platform,
            &env,
            context.home_dir,
            home_path.as_deref(),
        );
        let ambient_home =
            resolve_base_codex_home(context.platform, &env, context.home_dir, None);
        let has_dedicated_account_home = home_path_raw.is_some()
            && !paths_reference_same_location(context.platform, &source_home, &ambient_home);
        let shadow_home_resolved = shadow_home.as_deref().map(|value| {
            resolve_base_codex_home(context.platform, &env, context.home_dir, Some(value))
        });
        let segment = codex_overlay_account_segment(
            account_id.as_deref().unwrap_or(""),
            &source_home,
            shadow_home_resolved.as_deref(),
        );
        let runtime_home = if !context.base_dir.trim().is_empty() {
            context.base_dir.trim().to_string()
        } else {
            Path::new(&source_home)
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(".synara")
                .join("runtime")
                .to_string_lossy()
                .into_owned()
        };
        let mut overlay_home = Path::new(&runtime_home).join("codex-home-overlay");
        if let Some(segment) = &segment {
            overlay_home = overlay_home.join("accounts").join(segment);
        }
        let overlay_home = overlay_home.to_string_lossy().into_owned();
        if let Some(shadow) = shadow_home_resolved {
            shadow
        } else if segment.is_some() && !has_dedicated_account_home {
            overlay_home
        } else {
            source_home
        }
    } else {
        resolve_base_codex_home(
            context.platform,
            &env,
            context.home_dir,
            home_path.as_deref(),
        )
    };
    env_set(context.platform, &mut env, "CODEX_HOME", codex_home);
    let env = sanitize_provider_child_env("codex", context.platform, &env);
    let home_dir = env_get(context.platform, &env, "HOME")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(context.home_dir)
        .to_string();
    let configured_binary = trim_config_string(config, "binaryPath")
        .filter(|value| value != "codex");
    let codex_binary_path = configured_binary.unwrap_or_else(|| {
        provider_settings_binary_path(context.settings, "codex", "codex")
    });
    let claude_binary_path =
        provider_settings_binary_path(context.settings, "claudeAgent", "claude");
    let binary = codex_binary_path.clone();
    DriverContext {
        env,
        home_dir,
        isolate_credentials,
        codex_binary_path,
        claude_binary_path,
        binary,
    }
}

fn claude_home_environment(platform: &str, home_path: &str) -> Vec<(String, String)> {
    let mut env = vec![("HOME".to_string(), home_path.to_string())];
    if platform_is_windows(platform) {
        env.push(("USERPROFILE".to_string(), home_path.to_string()));
        let normalized = home_path.replace('/', "\\");
        let app_data = Path::new(&normalized).join("AppData");
        env.push((
            "APPDATA".to_string(),
            app_data.join("Roaming").to_string_lossy().into_owned(),
        ));
        env.push((
            "LOCALAPPDATA".to_string(),
            app_data.join("Local").to_string_lossy().into_owned(),
        ));
        let bytes = normalized.as_bytes();
        if bytes.len() >= 3 && bytes[1] == b':' && bytes[2] == b'\\' {
            env.push(("HOMEDRIVE".to_string(), normalized[..2].to_string()));
            env.push(("HOMEPATH".to_string(), normalized[2..].to_string()));
        }
    }
    env
}

fn load_flag_enabled(platform: &str, env: &[(String, String)], key: &str) -> bool {
    env_get(platform, env, key)
        .map(|value| {
            let normalized = value.trim().to_ascii_lowercase();
            !normalized.is_empty() && normalized != "0" && normalized != "false"
        })
        .unwrap_or(false)
}

fn read_json_record(path: &Path) -> Option<Map<String, Value>> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<Value>(&text)
        .ok()?
        .as_object()
        .cloned()
}

const CODEX_KEYCHAIN_SERVICE: &str = "Codex Auth";
const CLAUDE_KEYCHAIN_SERVICE: &str = "Claude Code-credentials";

fn read_keychain_password(platform: &str, service: &str, account: Option<&str>) -> Option<String> {
    if platform != "darwin" {
        return None;
    }
    let mut command = std::process::Command::new("security");
    command.args(["find-generic-password", "-s", service, "-w"]);
    if let Some(account) = account {
        command.args(["-a", account]);
    }
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8(output.stdout).ok()?;
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn decode_keychain_json(value: &str) -> Option<Value> {
    let trimmed = value.trim();
    if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
        return Some(parsed);
    }
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if hex.is_empty()
        || hex.len() % 2 != 0
        || !hex.as_bytes().iter().all(u8::is_ascii_hexdigit)
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for index in (0..hex.len()).step_by(2) {
        bytes.push(u8::from_str_radix(&hex[index..index + 2], 16).ok()?);
    }
    serde_json::from_str::<Value>(&String::from_utf8(bytes).ok()?).ok()
}

fn codex_auth_account_id(record: &Map<String, Value>) -> Option<Option<String>> {
    let tokens = record.get("tokens").and_then(Value::as_object);
    let access_token = tokens
        .and_then(|tokens| tokens.get("access_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if access_token.is_none() {
        return None;
    }
    let account_id = tokens
        .and_then(|tokens| tokens.get("account_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    Some(account_id)
}

fn claude_has_usable_cli_credentials(
    platform: &str,
    env: &[(String, String)],
    home_dir: &str,
) -> bool {
    let resolved_home = (!home_dir.trim().is_empty())
        .then_some(home_dir)
        .or_else(|| {
            env_get(platform, env, "HOME")
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .unwrap_or(home_dir);
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut push = |path: PathBuf| {
        if !paths.contains(&path) {
            paths.push(path);
        }
    };
    if let Some(config_dir) = env_get(platform, env, "CLAUDE_CONFIG_DIR")
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        push(Path::new(config_dir).join(".credentials.json"));
    }
    push(Path::new(resolved_home).join(".claude").join(".credentials.json"));
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as f64)
        .unwrap_or(0.0);
    for path in paths {
        let Some(record) = read_json_record(&path) else {
            continue;
        };
        let Some(oauth) = record.get("claudeAiOauth").and_then(Value::as_object) else {
            continue;
        };
        let access_token = oauth
            .get("accessToken")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let refresh_token = oauth
            .get("refreshToken")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if access_token.is_none() && refresh_token.is_none() {
            continue;
        }
        let expires_at = oauth.get("expiresAt").and_then(Value::as_f64);
        let usable = expires_at.is_none_or(|expiry| expiry > now_ms)
            || refresh_token.is_some();
        if usable {
            return true;
        }
    }
    false
}

fn claude_credentials_record_has_token(record: &Map<String, Value>) -> bool {
    record
        .get("claudeAiOauth")
        .and_then(Value::as_object)
        .and_then(|oauth| oauth.get("accessToken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|value| !value.is_empty())
}

fn claude_has_credentials(
    platform: &str,
    env: &[(String, String)],
    home_dir: &str,
    isolate_credentials: bool,
) -> bool {
    let secure_storage = env_get(platform, env, "CLAUDE_SECURESTORAGE_CONFIG_DIR");
    let strict_credentials = isolate_credentials || secure_storage.is_some();
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut push = |path: PathBuf| {
        if !paths.contains(&path) {
            paths.push(path);
        }
    };
    if strict_credentials {
        let credential_dir = match secure_storage {
            Some(value) if !value.is_empty() => value.to_string(),
            Some(_) => Path::new(home_dir)
                .join(".claude")
                .to_string_lossy()
                .into_owned(),
            None => env_get(platform, env, "CLAUDE_CONFIG_DIR")
                .map(str::to_string)
                .unwrap_or_else(|| {
                    Path::new(home_dir)
                        .join(".claude")
                        .to_string_lossy()
                        .into_owned()
                }),
        };
        push(Path::new(&nfc_normalized(&credential_dir)).join(".credentials.json"));
    } else if let Some(config_dir) = env_get(platform, env, "CLAUDE_CONFIG_DIR")
        .filter(|value| !value.is_empty())
    {
        push(Path::new(config_dir).join(".credentials.json"));
    }
    if !strict_credentials {
        push(Path::new(home_dir).join(".claude").join(".credentials.json"));
    }
    for path in paths {
        let Some(record) = read_json_record(&path) else {
            continue;
        };
        if claude_credentials_record_has_token(&record) {
            return true;
        }
    }
    let keychain_directory = match secure_storage {
        Some(value) => Some(value),
        None => env_get(platform, env, "CLAUDE_CONFIG_DIR"),
    };
    if strict_credentials && keychain_directory.is_none() {
        return false;
    }
    let keychain_service = match keychain_directory.filter(|value| !value.is_empty()) {
        Some(directory) => {
            let digest = Sha256::digest(nfc_normalized(directory).as_bytes());
            let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
            format!("{CLAUDE_KEYCHAIN_SERVICE}-{}", &hex[..8])
        }
        None => CLAUDE_KEYCHAIN_SERVICE.to_string(),
    };
    let keychain_account = env_get(platform, env, "USER")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            env_get(platform, env, "LOGNAME")
                .map(str::trim)
                .filter(|value| !value.is_empty())
        });
    let secret = keychain_account
        .and_then(|account| read_keychain_password(platform, &keychain_service, Some(account)))
        .or_else(|| read_keychain_password(platform, &keychain_service, None));
    secret
        .and_then(|value| decode_keychain_json(&value))
        .and_then(|value| value.as_object().cloned())
        .is_some_and(|record| claude_credentials_record_has_token(&record))
}

fn build_claude_context(
    context: &RecoveryBindingContext<'_>,
    instance: &crate::provider_instances::ResolvedInstance,
) -> DriverContext {
    let selected = fresh_selected_environment(context, instance);
    let config = &instance.config;
    let configured_home = trim_config_string(config, "homePath")
        .map(|value| expand_account_home(&value, context.home_dir));
    let indexed_environment_home = env_get(context.platform, &selected.selected_env, "HOME")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            if platform_is_windows(context.platform) {
                env_get(context.platform, &selected.selected_env, "USERPROFILE")
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            } else {
                None
            }
        })
        .map(|value| expand_account_home(value, context.home_dir));
    let needs_isolated_home = configured_home.is_none()
        && indexed_environment_home.is_none()
        && (selected.selected_specified || instance.instance_id != "claudeAgent");
    let isolated_home = needs_isolated_home.then(|| {
        crate::claude_environment::isolated_home_path(
            context.state_dir,
            Some(&instance.instance_id),
        )
    });
    let use_macos_config_isolation =
        context.platform == "darwin" && isolated_home.is_some();
    let effective_home = configured_home
        .clone()
        .or(indexed_environment_home.clone())
        .or_else(|| {
            if use_macos_config_isolation {
                None
            } else {
                isolated_home.clone()
            }
        });
    let mut env = context.base_env.to_vec();
    if platform_is_windows(context.platform) {
        let mut normalized = Vec::new();
        for (key, value) in env {
            env_set(context.platform, &mut normalized, &key, value);
        }
        env = normalized;
    }
    let boundary = effective_home.is_some()
        || isolated_home.is_some()
        || selected.selected_specified;
    if boundary {
        crate::provider_env::isolate_claude_account_environment(&mut env);
    }
    for (key, value) in &selected.selected_env {
        env_set(context.platform, &mut env, key, value.clone());
    }
    if use_macos_config_isolation {
        let system_home = if context.home_dir.trim().is_empty() {
            env_get(context.platform, &env, "HOME")
                .unwrap_or("")
                .to_string()
        } else {
            context.home_dir.to_string()
        };
        env_set(context.platform, &mut env, "HOME", system_home);
        let isolated = isolated_home.clone().unwrap_or_default();
        let selected_config_dir = env_get(
            context.platform,
            &selected.selected_env,
            "CLAUDE_CONFIG_DIR",
        )
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            Path::new(&isolated)
                .join(".claude")
                .to_string_lossy()
                .into_owned()
        });
        env_set(
            context.platform,
            &mut env,
            "CLAUDE_CONFIG_DIR",
            selected_config_dir.clone(),
        );
        let selected_secure = env_get(
            context.platform,
            &selected.selected_env,
            "CLAUDE_SECURESTORAGE_CONFIG_DIR",
        )
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or(selected_config_dir);
        env_set(
            context.platform,
            &mut env,
            "CLAUDE_SECURESTORAGE_CONFIG_DIR",
            selected_secure,
        );
    }
    if let Some(effective_home) = &effective_home {
        for (key, value) in claude_home_environment(context.platform, effective_home) {
            env_set(context.platform, &mut env, &key, value);
        }
        if configured_home.is_none()
            && indexed_environment_home.is_some()
            && selected.selected_specified
        {
            if let Some(home) = env_get(context.platform, &selected.selected_env, "HOME")
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                env_set(
                    context.platform,
                    &mut env,
                    "HOME",
                    expand_account_home(home, context.home_dir),
                );
            }
            if platform_is_windows(context.platform) {
                for key in [
                    "USERPROFILE",
                    "APPDATA",
                    "LOCALAPPDATA",
                    "HOMEDRIVE",
                    "HOMEPATH",
                ] {
                    let Some(value) = env_get(context.platform, &selected.selected_env, key)
                    else {
                        continue;
                    };
                    let value = if key == "USERPROFILE" && !value.trim().is_empty() {
                        expand_account_home(value, context.home_dir)
                    } else {
                        value.to_string()
                    };
                    env_set(context.platform, &mut env, key, value);
                }
            }
        }
    }
    if effective_home.is_some()
        && (!selected.selected_specified
            || env_get(
                context.platform,
                &selected.selected_env,
                "CLAUDE_CONFIG_DIR",
            )
            .is_none())
    {
        env_remove(context.platform, &mut env, "CLAUDE_CONFIG_DIR");
    }
    let credential_home = effective_home
        .clone()
        .unwrap_or_else(|| context.home_dir.to_string());
    if effective_home.is_none() && !context.home_dir.trim().is_empty() {
        env_set(
            context.platform,
            &mut env,
            "HOME",
            context.home_dir.to_string(),
        );
    }
    let has_local_auth =
        claude_has_usable_cli_credentials(context.platform, &env, &credential_home);
    let external_auth = CLAUDE_EXTERNAL_AUTH_ENV_KEYS
        .iter()
        .any(|key| load_flag_enabled(context.platform, &env, key));
    if has_local_auth && !external_auth {
        for key in CLAUDE_DIRECT_CREDENTIAL_ENV_KEYS {
            let preserved = selected.selected_specified
                && env_get(context.platform, &selected.selected_env, key).is_some();
            if !preserved {
                env_remove(context.platform, &mut env, key);
            }
        }
    }
    let env = sanitize_provider_child_env("claudeAgent", context.platform, &env);
    let home_dir = env_get(context.platform, &env, "HOME")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(context.home_dir)
        .to_string();
    let isolate_credentials = !instance.is_default
        || selected.selected_specified
        || configured_home.is_some()
        || env_get(context.platform, &env, "CLAUDE_CONFIG_DIR")
            .is_some_and(|value| !value.is_empty())
        || env_get(context.platform, &env, "CLAUDE_SECURESTORAGE_CONFIG_DIR").is_some();
    let configured_binary = trim_config_string(config, "binaryPath")
        .filter(|value| value != "claude");
    let claude_binary_path = configured_binary.unwrap_or_else(|| {
        provider_settings_binary_path(context.settings, "claudeAgent", "claude")
    });
    let codex_binary_path = provider_settings_binary_path(context.settings, "codex", "codex");
    let binary = claude_binary_path.clone();
    DriverContext {
        env,
        home_dir,
        isolate_credentials,
        codex_binary_path,
        claude_binary_path,
        binary,
    }
}

fn codex_recovery_identity(
    context: &RecoveryBindingContext<'_>,
    driver: &DriverContext,
) -> Option<String> {
    let platform = context.platform;
    let env = driver.env.as_slice();
    if env_get(platform, env, "OPENAI_API_KEY")
        .is_some_and(|value| !value.trim().is_empty())
        || env_get(platform, env, "CODEX_API_KEY")
            .is_some_and(|value| !value.trim().is_empty())
    {
        return None;
    }
    let mut auth_paths: Vec<PathBuf> = Vec::new();
    if let Some(codex_home) = env_get(platform, env, "CODEX_HOME").filter(|value| !value.is_empty())
    {
        auth_paths.push(Path::new(codex_home).join("auth.json"));
    }
    if !driver.isolate_credentials {
        if let Some(xdg) = env_get(platform, env, "XDG_CONFIG_HOME")
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            auth_paths.push(Path::new(xdg).join("codex").join("auth.json"));
        }
        auth_paths.push(
            Path::new(&driver.home_dir)
                .join(".config")
                .join("codex")
                .join("auth.json"),
        );
        auth_paths.push(Path::new(&driver.home_dir).join(".codex").join("auth.json"));
    }
    for path in auth_paths {
        let Some(record) = read_json_record(&path) else {
            continue;
        };
        if let Some(account_id) = codex_auth_account_id(&record) {
            return account_id.map(|account_id| format!("codex-account:{account_id}"));
        }
    }
    if !driver.isolate_credentials {
        let keychain = read_keychain_password(platform, CODEX_KEYCHAIN_SERVICE, None);
        if let Some(record) = keychain
            .as_deref()
            .and_then(decode_keychain_json)
            .and_then(|value| value.as_object().cloned())
            && let Some(account_id) = codex_auth_account_id(&record)
        {
            return account_id.map(|account_id| format!("codex-account:{account_id}"));
        }
    }
    None
}

fn uuid_is_valid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (index, byte) in bytes.iter().enumerate() {
        match index {
            8 | 13 | 18 | 23 => {
                if *byte != b'-' {
                    return false;
                }
            }
            _ => {
                if !byte.is_ascii_hexdigit() {
                    return false;
                }
            }
        }
    }
    true
}

fn recovery_file_exists(path: &Path) -> Option<bool> {
    match std::fs::metadata(path) {
        Ok(_) => Some(true),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Some(false)
        }
        Err(_) => None,
    }
}

fn recovery_profile_home_in_use(path: &Path) -> Option<bool> {
    match std::fs::metadata(path) {
        Ok(metadata) => {
            if !metadata.is_dir() {
                return Some(true);
            }
            match std::fs::read_dir(path) {
                Ok(mut entries) => Some(entries.next().is_some()),
                Err(_) => Some(true),
            }
        }
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Some(false)
        }
        Err(_) => None,
    }
}

fn has_recovery_auth_override(record: &Map<String, Value>) -> bool {
    if record
        .get("apiKeyHelper")
        .is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
    {
        return true;
    }
    let Some(environment) = record.get("env").and_then(Value::as_object) else {
        return false;
    };
    CLAUDE_RECOVERY_AUTH_OVERRIDES
        .iter()
        .copied()
        .chain(["CLAUDE_CONFIG_DIR", "CLAUDE_SECURESTORAGE_CONFIG_DIR"])
        .any(|name| {
            environment
                .get(name)
                .is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
        })
}

fn claude_recovery_identity(
    context: &RecoveryBindingContext<'_>,
    driver: &DriverContext,
    working_directory: Option<&str>,
    project_root: Option<&str>,
) -> Option<String> {
    let platform = context.platform;
    let env = driver.env.as_slice();
    if CLAUDE_RECOVERY_AUTH_OVERRIDES.iter().any(|name| {
        env_get(platform, env, name).is_some_and(|value| !value.trim().is_empty())
    }) {
        return None;
    }
    if env_get(platform, env, "CLAUDE_CODE_ENTRYPOINT") == Some("claude-desktop-3p") {
        return None;
    }
    let working_directory = working_directory?;
    if !path_is_absolute(platform, working_directory) {
        return None;
    }
    if let Some(project_root) = project_root
        && !path_is_absolute(platform, project_root)
    {
        return None;
    }
    let selected_config = env_get(platform, env, "CLAUDE_CONFIG_DIR");
    let secure_storage = env_get(platform, env, "CLAUDE_SECURESTORAGE_CONFIG_DIR");
    if let Some(selected_config) = selected_config
        && (selected_config.trim().is_empty() || !path_is_absolute(platform, selected_config))
    {
        return None;
    }
    let config_home = nfc_normalized(&match selected_config {
        Some(value) => value.to_string(),
        None => Path::new(&driver.home_dir)
            .join(".claude")
            .to_string_lossy()
            .into_owned(),
    });
    if let Some(secure_storage) = secure_storage
        && (!path_is_absolute(platform, secure_storage)
            || nfc_normalized(secure_storage) != config_home)
    {
        return None;
    }
    let mut profile_homes = vec![Path::new(&driver.home_dir)
        .join(".config")
        .join("anthropic")];
    if let Some(xdg) = env_get(platform, env, "XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        profile_homes.push(Path::new(xdg).join("anthropic"));
    }
    for path in profile_homes {
        if recovery_profile_home_in_use(&path)? {
            return None;
        }
    }
    let mut settings_paths: Vec<PathBuf> = Vec::new();
    let mut push_setting = |path: PathBuf| {
        if !settings_paths.contains(&path) {
            settings_paths.push(path);
        }
    };
    push_setting(Path::new(&config_home).join("settings.json"));
    push_setting(Path::new(&config_home).join("settings.local.json"));
    let mut linked_checkout = false;
    let mut known_main_checkout = false;
    let mut starts: Vec<PathBuf> = vec![PathBuf::from(working_directory)];
    if let Some(project_root) = project_root {
        let path = PathBuf::from(project_root);
        if !starts.contains(&path) {
            starts.push(path);
        }
    }
    for start in starts {
        let mut directory = start;
        loop {
            push_setting(directory.join(".claude").join("settings.json"));
            push_setting(directory.join(".claude").join("settings.local.json"));
            let git_path = directory.join(".git");
            if recovery_file_exists(&git_path)? {
                let metadata = std::fs::metadata(&git_path).ok()?;
                if metadata.is_dir() {
                    known_main_checkout = true;
                } else {
                    linked_checkout = true;
                }
                break;
            }
            let Some(parent) = directory.parent() else {
                break;
            };
            if parent == directory {
                break;
            }
            directory = parent.to_path_buf();
        }
    }
    if linked_checkout && !known_main_checkout {
        return None;
    }
    let managed_settings = match platform {
        "darwin" => Some(PathBuf::from(
            "/Library/Application Support/ClaudeCode/managed-settings.json",
        )),
        "linux" => Some(PathBuf::from("/etc/claude-code/managed-settings.json")),
        _ => None,
    };
    let managed_settings = managed_settings?;
    if let Some(parent) = managed_settings.parent()
        && recovery_file_exists(&parent.join("managed-settings.d"))?
    {
        return None;
    }
    push_setting(managed_settings);
    for path in settings_paths {
        if !recovery_file_exists(&path)? {
            continue;
        }
        let record = read_json_record(&path)?;
        if has_recovery_auth_override(&record) {
            return None;
        }
    }
    if !claude_has_credentials(
        platform,
        env,
        &driver.home_dir,
        driver.isolate_credentials,
    ) {
        return None;
    }
    let legacy_path = Path::new(&config_home).join(".config.json");
    let profile_path = if recovery_file_exists(&legacy_path)? {
        legacy_path
    } else {
        Path::new(selected_config.unwrap_or(&driver.home_dir)).join(".claude.json")
    };
    let profile = read_json_record(&profile_path)?;
    if has_recovery_auth_override(&profile) {
        return None;
    }
    let oauth = profile.get("oauthAccount").and_then(Value::as_object)?;
    let account_uuid = oauth.get("accountUuid").and_then(Value::as_str)?;
    let organization_uuid = oauth.get("organizationUuid").and_then(Value::as_str)?;
    if !uuid_is_valid(account_uuid) || !uuid_is_valid(organization_uuid) {
        return None;
    }
    Some(
        serde_json::to_string(&json!([
            account_uuid.to_ascii_lowercase(),
            organization_uuid.to_ascii_lowercase(),
        ]))
        .unwrap_or_default(),
    )
}

fn environment_record(entries: &[(String, String)]) -> Value {
    let mut map = BTreeMap::new();
    for (key, value) in entries {
        map.insert(key.clone(), Value::String(value.clone()));
    }
    serde_json::to_value(map).unwrap_or(Value::Null)
}

fn credential_fingerprint(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    encoded.chars().take(18).collect()
}

pub(crate) fn recovery_binding_key(
    context: &RecoveryBindingContext<'_>,
    provider: &str,
    instance_id: &str,
    working_directory: Option<&str>,
    project_root: Option<&str>,
) -> Option<String> {
    if !matches!(provider, "codex" | "claudeAgent") {
        return None;
    }
    let instance = crate::provider_instances::derive_instances(context.settings)
        .into_iter()
        .find(|candidate| {
            candidate.enabled
                && candidate.driver == provider
                && candidate.instance_id == instance_id
        })?;
    let driver_context = if provider == "codex" {
        build_codex_context(context, &instance)
    } else {
        build_claude_context(context, &instance)
    };
    let identity = if provider == "codex" {
        codex_recovery_identity(context, &driver_context)?
    } else {
        claude_recovery_identity(context, &driver_context, working_directory, project_root)?
    };
    let resolve_cwd = working_directory
        .map(PathBuf::from)
        .or_else(|| {
            (!driver_context.home_dir.trim().is_empty())
                .then(|| PathBuf::from(&driver_context.home_dir))
        });
    let resolved_binary = crate::acp_runner::resolve_executable_in_environment(
        &driver_context.binary,
        &driver_context.env,
        resolve_cwd.as_deref(),
    )?;
    let resolved_binary = resolved_binary.to_string_lossy().into_owned();
    let mut material = Map::new();
    material.insert("identity".to_string(), Value::String(identity));
    material.insert(
        "resolvedBinary".to_string(),
        Value::String(resolved_binary),
    );
    material.insert(
        "driver".to_string(),
        Value::String(instance.driver.clone()),
    );
    material.insert(
        "instanceId".to_string(),
        Value::String(instance.instance_id.clone()),
    );
    material.insert("config".to_string(), instance.config.clone());
    material.insert(
        "environment".to_string(),
        environment_record(&instance.environment),
    );
    material.insert(
        "homeDir".to_string(),
        Value::String(driver_context.home_dir.clone()),
    );
    if let Some(working_directory) = working_directory {
        material.insert(
            "workingDirectory".to_string(),
            Value::String(working_directory.to_string()),
        );
    }
    if let Some(project_root) = project_root {
        material.insert(
            "projectRoot".to_string(),
            Value::String(project_root.to_string()),
        );
    }
    material.insert(
        "codexBinaryPath".to_string(),
        Value::String(driver_context.codex_binary_path.clone()),
    );
    material.insert(
        "claudeBinaryPath".to_string(),
        Value::String(driver_context.claude_binary_path.clone()),
    );
    material.insert(
        "isolateCredentials".to_string(),
        Value::Bool(driver_context.isolate_credentials),
    );
    let scope_keys = if provider == "codex" {
        CODEX_RECOVERY_ENVIRONMENT_KEYS
    } else {
        CLAUDE_RECOVERY_ENVIRONMENT_KEYS
    };
    let mut scope = Map::new();
    for key in scope_keys {
        let value = env_get(context.platform, &driver_context.env, key)
            .map(|value| Value::String(value.to_string()))
            .unwrap_or(Value::Null);
        scope.insert((*key).to_string(), value);
    }
    material.insert("environmentScope".to_string(), Value::Object(scope));
    let material = Value::Object(material).to_string();
    Some(credential_fingerprint(&material))
}

pub(crate) fn usage_limit_recovery_binding_key(
    provider: &str,
    instance_id: &str,
    working_directory: Option<&str>,
    project_root: Option<&str>,
) -> Option<String> {
    let settings = crate::server_settings::current();
    let base_env: Vec<(String, String)> = std::env::vars().collect();
    let home_dir = crate::server_lifecycle::canonical_workspace_roots()
        .0
        .to_string_lossy()
        .into_owned();
    let state_dir = crate::todo::state_dir();
    let base_dir = Path::new(&state_dir)
        .parent()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| state_dir.clone());
    let platform = if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(windows) {
        "win32"
    } else {
        "unknown"
    };
    recovery_binding_key(
        &RecoveryBindingContext {
            settings: &settings,
            base_env: &base_env,
            home_dir: &home_dir,
            base_dir: &base_dir,
            state_dir: &state_dir,
            platform,
        },
        provider,
        instance_id,
        working_directory,
        project_root,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

    struct Fixture {
        root: PathBuf,
        home: PathBuf,
        workspace: PathBuf,
        base_dir: PathBuf,
        state_dir: PathBuf,
        codex_exe: PathBuf,
        codex_exe_alt: PathBuf,
        claude_exe: PathBuf,
        claude_exe_alt: PathBuf,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "synara-binding-{}-{}-{}",
                std::process::id(),
                tag,
                NEXT_ID.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&root);
            let home = root.join("home");
            let workspace = root.join("workspace");
            let base_dir = root.join("base");
            let state_dir = base_dir.join("userdata");
            let bin = root.join("bin");
            for path in [&home, &workspace, &base_dir, &state_dir, &bin] {
                fs::create_dir_all(path).unwrap();
            }
            let codex_exe = make_executable(&bin, "codex-fixture");
            let codex_exe_alt = make_executable(&bin, "codex-alt-fixture");
            let claude_exe = make_executable(&bin, "claude-fixture");
            let claude_exe_alt = make_executable(&bin, "claude-alt-fixture");
            Self {
                root,
                home,
                workspace,
                base_dir,
                state_dir,
                codex_exe,
                codex_exe_alt,
                claude_exe,
                claude_exe_alt,
            }
        }

        fn write(&self, relative: &str, content: &str) -> PathBuf {
            let path = self.home.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, content).unwrap();
            path
        }

        fn env(&self) -> Vec<(String, String)> {
            vec![
                ("HOME".to_string(), self.home.display().to_string()),
                ("USERPROFILE".to_string(), self.home.display().to_string()),
            ]
        }

        fn context<'a>(
            &'a self,
            settings: &'a Value,
            base_env: &'a [(String, String)],
            platform: &'a str,
        ) -> RecoveryBindingContext<'a> {
            RecoveryBindingContext {
                settings,
                base_env,
                home_dir: self.home.to_str().unwrap(),
                base_dir: self.base_dir.to_str().unwrap(),
                state_dir: self.state_dir.to_str().unwrap(),
                platform,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn make_executable(dir: &Path, stem: &str) -> PathBuf {
        let file_name = if cfg!(windows) {
            format!("{stem}.exe")
        } else {
            stem.to_string()
        };
        let path = dir.join(file_name);
        fs::write(&path, "fixture").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&path, permissions).unwrap();
        }
        path
    }

    fn host_platform() -> &'static str {
        if cfg!(windows) {
            "win32"
        } else if cfg!(target_os = "macos") {
            "darwin"
        } else {
            "linux"
        }
    }

    fn codex_settings(fixture: &Fixture, binary: &Path) -> Value {
        json!({
            "providers": {
                "codex": {
                    "enabled": true,
                    "binaryPath": binary.to_string_lossy(),
                    "homePath": ""
                }
            },
            "providerInstances": {}
        })
    }

    fn write_codex_auth(
        fixture: &Fixture,
        account_id: &str,
        access_token: &str,
        refresh_token: &str,
    ) {
        fixture.write(
            ".codex/auth.json",
            &json!({
                "tokens": {
                    "access_token": access_token,
                    "refresh_token": refresh_token,
                    "account_id": account_id
                }
            })
            .to_string(),
        );
    }

    fn codex_key(
        fixture: &Fixture,
        settings: &Value,
        env: &[(String, String)],
        working_directory: &str,
    ) -> Option<String> {
        let context = fixture.context(settings, env, host_platform());
        recovery_binding_key(
            &context,
            "codex",
            "codex",
            Some(working_directory),
            Some(working_directory),
        )
    }

    fn claude_settings(fixture: &Fixture, binary: &Path) -> Value {
        json!({
            "providers": {
                "claudeAgent": {
                    "enabled": true,
                    "binaryPath": binary.to_string_lossy(),
                    "homePath": ""
                }
            },
            "providerInstances": {}
        })
    }

    fn write_claude_profile(
        fixture: &Fixture,
        account_uuid: &str,
        organization_uuid: &str,
        access_token: &str,
        refresh_token: &str,
    ) {
        fixture.write(
            ".claude.json",
            &json!({
                "oauthAccount": {
                    "accountUuid": account_uuid,
                    "organizationUuid": organization_uuid
                }
            })
            .to_string(),
        );
        fixture.write(
            ".claude/.credentials.json",
            &json!({
                "claudeAiOauth": {
                    "accessToken": access_token,
                    "refreshToken": refresh_token
                }
            })
            .to_string(),
        );
    }

    const ACCOUNT_A: &str = "11111111-1111-1111-1111-111111111111";
    const ACCOUNT_B: &str = "33333333-3333-3333-3333-333333333333";
    const ORG_A: &str = "22222222-2222-2222-2222-222222222222";
    const ORG_B: &str = "44444444-4444-4444-4444-444444444444";

    fn claude_key(
        fixture: &Fixture,
        settings: &Value,
        env: &[(String, String)],
        working_directory: &str,
        platform: &str,
    ) -> Option<String> {
        let context = fixture.context(settings, env, platform);
        recovery_binding_key(
            &context,
            "claudeAgent",
            "claudeAgent",
            Some(working_directory),
            Some(working_directory),
        )
    }

    #[test]
    fn codex_binding_is_stable_across_token_rotation_and_unrelated_env() {
        let fixture = Fixture::new("codex-stable");
        let settings = codex_settings(&fixture, &fixture.codex_exe);
        let env = fixture.env();
        write_codex_auth(&fixture, "acct-a", "access-one", "refresh-one");
        let working = fixture.workspace.to_str().unwrap();
        let first = codex_key(&fixture, &settings, &env, working).unwrap();
        assert_eq!(first.len(), 18);
        assert!(!first.contains("access-one"));
        assert!(!first.contains("refresh-one"));

        write_codex_auth(&fixture, "acct-a", "access-rotated", "refresh-rotated");
        let mut rotated_env = env.clone();
        rotated_env.push(("SYNARA_AUTH_TOKEN".to_string(), "server-token".to_string()));
        rotated_env.push(("PATH".to_string(), "/different/restart/path".to_string()));
        let rotated = codex_key(&fixture, &settings, &rotated_env, working).unwrap();
        assert_eq!(rotated, first);

        write_codex_auth(&fixture, "acct-b", "access-rotated", "refresh-rotated");
        let other_account = codex_key(&fixture, &settings, &rotated_env, working).unwrap();
        assert_ne!(other_account, first);

        let other_workspace = fixture.root.join("workspace-b");
        fs::create_dir_all(&other_workspace).unwrap();
        let other_workspace_key = codex_key(
            &fixture,
            &settings,
            &rotated_env,
            other_workspace.to_str().unwrap(),
        )
        .unwrap();
        assert_ne!(other_workspace_key, other_account);
    }

    #[test]
    fn codex_binding_invalidates_on_executable_environment_and_config_changes() {
        let fixture = Fixture::new("codex-invalidate");
        write_codex_auth(&fixture, "acct-a", "access", "refresh");
        let settings = codex_settings(&fixture, &fixture.codex_exe);
        let env = fixture.env();
        let working = fixture.workspace.to_str().unwrap();
        let first = codex_key(&fixture, &settings, &env, working).unwrap();

        let other_binary_settings = codex_settings(&fixture, &fixture.codex_exe_alt);
        let other_binary = codex_key(&fixture, &other_binary_settings, &env, working).unwrap();
        assert_ne!(other_binary, first);

        let mut endpoint_env = env.clone();
        endpoint_env.push((
            "OPENAI_BASE_URL".to_string(),
            "https://provider-b.example.test".to_string(),
        ));
        let endpoint = codex_key(&fixture, &settings, &endpoint_env, working).unwrap();
        assert_ne!(endpoint, first);

        let secret = "binding-secret-value";
        let mut instance_settings = settings.clone();
        instance_settings["providerInstances"] = json!({
            "codex": {
                "driver": "codex",
                "enabled": true,
                "config": {
                    "homePath": "",
                    "binaryPath": fixture.codex_exe.to_string_lossy()
                },
                "environment": [
                    {"name": "OPENAI_API_KEY", "value": secret, "sensitive": true}
                ]
            }
        });
        let with_secret = codex_key(&fixture, &instance_settings, &env, working);
        assert!(with_secret.is_none());

        let mut route_settings = settings.clone();
        route_settings["providerInstances"] = json!({
            "codex": {
                "driver": "codex",
                "enabled": true,
                "config": {
                    "homePath": "",
                    "binaryPath": fixture.codex_exe.to_string_lossy()
                },
                "environment": [
                    {"name": "CUSTOM_ACCOUNT_ROUTE", "value": secret, "sensitive": true}
                ]
            }
        });
        let route_one = codex_key(&fixture, &route_settings, &env, working).unwrap();
        assert!(!route_one.contains(secret));
        route_settings["providerInstances"]["codex"]["environment"] = json!([
            {"name": "CUSTOM_ACCOUNT_ROUTE", "value": "replacement-secret", "sensitive": true}
        ]);
        let route_two = codex_key(&fixture, &route_settings, &env, working).unwrap();
        assert_ne!(route_two, route_one);
        assert!(!route_two.contains("replacement-secret"));

        instance_settings["providerInstances"]["codex"]["enabled"] = json!(false);
        assert!(codex_key(&fixture, &instance_settings, &env, working).is_none());
    }

    #[test]
    fn codex_binding_refuses_unproven_identity_and_unresolved_executable() {
        let fixture = Fixture::new("codex-refuse");
        let settings = codex_settings(&fixture, &fixture.codex_exe);
        let env = fixture.env();
        let working = fixture.workspace.to_str().unwrap();

        assert!(codex_key(&fixture, &settings, &env, working).is_none());

        write_codex_auth(&fixture, "acct-a", "access", "refresh");
        let missing_binary = fixture.root.join("missing-codex.exe");
        let missing_settings = codex_settings(&fixture, &missing_binary);
        assert!(codex_key(&fixture, &missing_settings, &env, working).is_none());

        let mut api_key_env = env.clone();
        api_key_env.push(("OPENAI_API_KEY".to_string(), "sk-test".to_string()));
        assert!(codex_key(&fixture, &settings, &api_key_env, working).is_none());

        let mut codex_key_env = env.clone();
        codex_key_env.push(("CODEX_API_KEY".to_string(), "sk-test".to_string()));
        assert!(codex_key(&fixture, &settings, &codex_key_env, working).is_none());

        let context = fixture.context(&settings, &env, host_platform());
        assert!(recovery_binding_key(
            &context,
            "cursor",
            "cursor",
            Some(working),
            Some(working),
        )
        .is_none());
    }

    #[test]
    fn claude_binding_matches_upstream_identity_proofs() {
        let fixture = Fixture::new("claude-identity");
        let settings = claude_settings(&fixture, &fixture.claude_exe);
        let env = fixture.env();
        let working = fixture.workspace.to_str().unwrap();
        write_claude_profile(&fixture, ACCOUNT_A, ORG_A, "access-one", "refresh-one");
        let first = claude_key(&fixture, &settings, &env, working, "linux").unwrap();
        assert_eq!(first.len(), 18);
        assert!(!first.contains("access-one"));
        assert!(!first.contains("refresh-one"));

        write_claude_profile(&fixture, ACCOUNT_A, ORG_A, "access-rotated", "refresh-rotated");
        let mut rotated_env = env.clone();
        rotated_env.push(("SYNARA_AUTH_TOKEN".to_string(), "server-token".to_string()));
        let rotated = claude_key(&fixture, &settings, &rotated_env, working, "linux").unwrap();
        assert_eq!(rotated, first);

        write_claude_profile(&fixture, ACCOUNT_A, ORG_B, "access-rotated", "refresh-rotated");
        let other_org = claude_key(&fixture, &settings, &rotated_env, working, "linux").unwrap();
        assert_ne!(other_org, first);

        write_claude_profile(&fixture, ACCOUNT_B, ORG_A, "access-rotated", "refresh-rotated");
        let other_account =
            claude_key(&fixture, &settings, &rotated_env, working, "linux").unwrap();
        assert_ne!(other_account, first);
        assert_ne!(other_account, other_org);

        let mut oauth_settings = settings.clone();
        oauth_settings["providerInstances"] = json!({
            "claudeAgent": {
                "driver": "claudeAgent",
                "enabled": true,
                "config": {
                    "binaryPath": fixture.claude_exe.to_string_lossy(),
                    "homePath": ""
                },
                "environment": [
                    {"name": "CLAUDE_CODE_OAUTH_TOKEN", "value": "env-oauth-token"}
                ]
            }
        });
        assert!(claude_key(
            &fixture,
            &oauth_settings,
            &rotated_env,
            working,
            "linux"
        )
        .is_none());

        assert!(claude_key(&fixture, &settings, &rotated_env, working, "win32").is_none());

        let alt_settings = claude_settings(&fixture, &fixture.claude_exe_alt);
        let alt_binary = claude_key(&fixture, &alt_settings, &rotated_env, working, "linux").unwrap();
        assert_ne!(alt_binary, other_account);

        assert!(claude_key(&fixture, &settings, &rotated_env, "relative/workspace", "linux")
            .is_none());

        write_claude_profile(&fixture, ACCOUNT_A, ORG_A, "access-rotated", "refresh-rotated");
        fs::remove_file(fixture.home.join(".claude/.credentials.json")).unwrap();
        assert!(claude_key(&fixture, &settings, &rotated_env, working, "linux").is_none());
    }

    #[test]
    fn claude_binding_refuses_settings_auth_overrides() {
        let fixture = Fixture::new("claude-override");
        let settings = claude_settings(&fixture, &fixture.claude_exe);
        let env = fixture.env();
        let working = fixture.workspace.to_str().unwrap();
        write_claude_profile(&fixture, ACCOUNT_A, ORG_A, "access", "refresh");
        assert!(claude_key(&fixture, &settings, &env, working, "linux").is_some());

        fixture.write(
            ".claude/settings.local.json",
            &json!({
                "env": {
                    "ANTHROPIC_API_KEY": "settings-secret"
                }
            })
            .to_string(),
        );
        assert!(claude_key(&fixture, &settings, &env, working, "linux").is_none());
    }

    #[test]
    fn binding_material_tracks_both_provider_binary_paths() {
        let fixture = Fixture::new("binary-pair");
        write_codex_auth(&fixture, "acct-a", "access", "refresh");
        write_claude_profile(&fixture, ACCOUNT_A, ORG_A, "access", "refresh");
        let env = fixture.env();
        let working = fixture.workspace.to_str().unwrap();

        let mut codex_settings = codex_settings(&fixture, &fixture.codex_exe);
        codex_settings["providers"]["claudeAgent"] =
            json!({ "binaryPath": fixture.claude_exe.to_string_lossy() });
        let codex_base = codex_key(&fixture, &codex_settings, &env, working).unwrap();
        codex_settings["providers"]["claudeAgent"] =
            json!({ "binaryPath": fixture.claude_exe_alt.to_string_lossy() });
        let codex_claude_binary_changed =
            codex_key(&fixture, &codex_settings, &env, working).unwrap();
        assert_ne!(codex_base, codex_claude_binary_changed);

        let mut claude_settings = claude_settings(&fixture, &fixture.claude_exe);
        claude_settings["providers"]["codex"] =
            json!({ "binaryPath": fixture.codex_exe.to_string_lossy() });
        let claude_base = claude_key(&fixture, &claude_settings, &env, working, "linux").unwrap();
        claude_settings["providers"]["codex"] =
            json!({ "binaryPath": fixture.codex_exe_alt.to_string_lossy() });
        let claude_codex_binary_changed =
            claude_key(&fixture, &claude_settings, &env, working, "linux").unwrap();
        assert_ne!(claude_base, claude_codex_binary_changed);
    }

    #[test]
    fn binding_uses_provider_context_binary_without_rust_harness_env_fallbacks() {
        let fixture = Fixture::new("binary-env");
        write_codex_auth(&fixture, "acct-a", "access", "refresh");
        write_claude_profile(&fixture, ACCOUNT_A, ORG_A, "access", "refresh");
        let settings = codex_settings(&fixture, &fixture.codex_exe);
        let env = fixture.env();
        let working = fixture.workspace.to_str().unwrap();
        let codex_base = codex_key(&fixture, &settings, &env, working).unwrap();
        let mut codex_env = env.clone();
        codex_env.push((
            "SYNARA_CODEX_CLI".to_string(),
            fixture.codex_exe_alt.to_string_lossy().into_owned(),
        ));
        codex_env.push((
            "CODEX_BINARY_PATH".to_string(),
            fixture.codex_exe_alt.to_string_lossy().into_owned(),
        ));
        assert_eq!(codex_key(&fixture, &settings, &codex_env, working).unwrap(), codex_base);

        let claude_settings = claude_settings(&fixture, &fixture.claude_exe);
        let claude_base = claude_key(&fixture, &claude_settings, &env, working, "linux").unwrap();
        let mut claude_env = env.clone();
        claude_env.push((
            "SYNARA_CLAUDE_CLI".to_string(),
            fixture.claude_exe_alt.to_string_lossy().into_owned(),
        ));
        claude_env.push((
            "CLAUDE_BINARY_PATH".to_string(),
            fixture.claude_exe_alt.to_string_lossy().into_owned(),
        ));
        assert_eq!(
            claude_key(&fixture, &claude_settings, &claude_env, working, "linux").unwrap(),
            claude_base
        );
    }

    #[test]
    fn codex_binding_prefers_codex_home_auth_and_stops_at_first_oauth_record() {
        let fixture = Fixture::new("codex-order");
        let settings = codex_settings(&fixture, &fixture.codex_exe);
        let working = fixture.workspace.to_str().unwrap();
        write_codex_auth(&fixture, "acct-home", "access-home", "refresh-home");
        let base_env = fixture.env();
        let home_key = codex_key(&fixture, &settings, &base_env, working).unwrap();

        let custom_home = fixture.root.join("codex-custom");
        fs::create_dir_all(&custom_home).unwrap();
        fs::write(
            custom_home.join("auth.json"),
            json!({
                "tokens": {
                    "access_token": "access-custom",
                    "refresh_token": "refresh-custom",
                    "account_id": "acct-custom"
                }
            })
            .to_string(),
        )
        .unwrap();
        let mut custom_env = base_env.clone();
        custom_env.push((
            "CODEX_HOME".to_string(),
            custom_home.to_string_lossy().into_owned(),
        ));
        let custom_key = codex_key(&fixture, &settings, &custom_env, working).unwrap();
        assert_ne!(custom_key, home_key);

        write_codex_auth(&fixture, "acct-home-rotated", "access", "refresh");
        assert_eq!(
            codex_key(&fixture, &settings, &custom_env, working).unwrap(),
            custom_key
        );

        fs::write(
            custom_home.join("auth.json"),
            json!({
                "tokens": {
                    "access_token": "access-custom",
                    "refresh_token": "refresh-custom"
                }
            })
            .to_string(),
        )
        .unwrap();
        assert!(codex_key(&fixture, &settings, &custom_env, working).is_none());
    }

    #[test]
    fn claude_binding_enforces_config_and_secure_storage_homes() {
        let fixture = Fixture::new("claude-homes");
        let settings = claude_settings(&fixture, &fixture.claude_exe);
        let working = fixture.workspace.to_str().unwrap();
        write_claude_profile(&fixture, ACCOUNT_A, ORG_A, "access", "refresh");

        let config_dir = fixture.root.join("config-claude");
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(
            config_dir.join(".credentials.json"),
            json!({
                "claudeAiOauth": {
                    "accessToken": "config-access",
                    "refreshToken": "config-refresh"
                }
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            config_dir.join(".claude.json"),
            json!({
                "oauthAccount": {
                    "accountUuid": ACCOUNT_A,
                    "organizationUuid": ORG_A
                }
            })
            .to_string(),
        )
        .unwrap();
        let mut env = fixture.env();
        env.push((
            "CLAUDE_CONFIG_DIR".to_string(),
            config_dir.to_string_lossy().into_owned(),
        ));
        assert!(claude_key(&fixture, &settings, &env, working, "linux").is_some());

        let mut matching_secure_env = env.clone();
        matching_secure_env.push((
            "CLAUDE_SECURESTORAGE_CONFIG_DIR".to_string(),
            config_dir.to_string_lossy().into_owned(),
        ));
        assert!(claude_key(
            &fixture,
            &settings,
            &matching_secure_env,
            working,
            "linux"
        )
        .is_some());

        let mut other_secure_env = env.clone();
        other_secure_env.push((
            "CLAUDE_SECURESTORAGE_CONFIG_DIR".to_string(),
            fixture.root.join("other-secure").to_string_lossy().into_owned(),
        ));
        assert!(claude_key(
            &fixture,
            &settings,
            &other_secure_env,
            working,
            "linux"
        )
        .is_none());
    }

    #[test]
    fn claude_binding_isolates_instance_credentials_from_ambient_home() {
        let fixture = Fixture::new("claude-isolated");
        let mut settings = claude_settings(&fixture, &fixture.claude_exe);
        settings["providerInstances"] = json!({
            "claudeAgent": {
                "driver": "claudeAgent",
                "enabled": true,
                "environment": [{"name": "CUSTOM_ACCOUNT_ROUTE", "value": "instance"}]
            }
        });
        let env = fixture.env();
        let working = fixture.workspace.to_str().unwrap();
        write_claude_profile(&fixture, ACCOUNT_A, ORG_A, "access", "refresh");
        assert!(claude_key(&fixture, &settings, &env, working, "linux").is_none());

        let isolated_home = crate::claude_environment::isolated_home_path(
            fixture.state_dir.to_str().unwrap(),
            Some("claudeAgent"),
        );
        let isolated = PathBuf::from(&isolated_home);
        fs::create_dir_all(isolated.join(".claude")).unwrap();
        fs::write(
            isolated.join(".claude").join(".credentials.json"),
            json!({
                "claudeAiOauth": {
                    "accessToken": "isolated-access",
                    "refreshToken": "isolated-refresh"
                }
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            isolated.join(".claude.json"),
            json!({
                "oauthAccount": {
                    "accountUuid": ACCOUNT_A,
                    "organizationUuid": ORG_A
                }
            })
            .to_string(),
        )
        .unwrap();
        assert!(claude_key(&fixture, &settings, &env, working, "linux").is_some());
    }

    #[test]
    fn path_is_absolute_matches_node_platform_semantics() {
        assert!(path_is_absolute("linux", "/workspace"));
        assert!(!path_is_absolute("linux", "relative/workspace"));
        if !cfg!(windows) {
            assert!(!path_is_absolute("linux", "C:/workspace"));
        }
        assert!(path_is_absolute("win32", "C:/workspace"));
        assert!(path_is_absolute("win32", "C:\\workspace"));
        assert!(path_is_absolute("win32", "/workspace"));
        assert!(path_is_absolute("win32", "\\workspace"));
        assert!(!path_is_absolute("win32", "C:workspace"));
        assert!(!path_is_absolute("win32", "relative"));
    }

    #[test]
    fn decode_keychain_json_accepts_direct_and_hex_payloads() {
        assert_eq!(
            decode_keychain_json("{\"claudeAiOauth\":{\"accessToken\":\"a\"}}"),
            Some(json!({"claudeAiOauth": {"accessToken": "a"}}))
        );
        let encoded: String = "{\"a\":1}"
            .bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(decode_keychain_json(&encoded), Some(json!({"a": 1})));
        assert_eq!(decode_keychain_json(&format!("0x{encoded}")), Some(json!({"a": 1})));
        assert_eq!(decode_keychain_json("not-json"), None);
    }
}
