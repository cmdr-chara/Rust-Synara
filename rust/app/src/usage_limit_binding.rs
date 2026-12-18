//! Native account and launch identity binding for usage-limit recovery waits,
//! ported from upstream providerUsageRecoveryBindingKey and provider recovery
//! identity proofs. Only the final opaque SHA-256 fingerprint is returned;
//! credential, configuration, and environment values enter the hash in memory
//! and are never persisted or logged.

use base64::Engine as _;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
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

const SYNARA_CODEX_HOME_OVERLAY_DIR: &str = "codex-home-overlay";
const SYNARA_CODEX_HOME_ACCOUNT_OVERLAYS_DIR: &str = "accounts";
const CODEX_LEGACY_SHARED_CONTINUATION_MARKER_FILE: &str = "synara-shared-continuation-v1.json";
const CODEX_SHARED_CONTINUATION_MARKER_FILE: &str = "synara-shared-continuation-v2.json";
const CODEX_SHARED_CONTINUATION_MARKER_VERSION: u64 = 2;
const CODEX_SHARED_CONTINUATION_DIRECTORIES: &[&str] = &["sessions", "archived_sessions"];
const CODEX_SHARED_CONTINUATION_FILES: &[&str] = &["history.jsonl", "session_index.jsonl"];
const CODEX_SHARED_CONTINUATION_V1_PREFIX: &str = "codex:shared-v1:";
const CODEX_SHARED_CONTINUATION_V2_PREFIX: &str = "codex:shared-v2:";
const CODEX_IMPORT_CONTINUATION_PREFIX: &str = "codex:import-v1:";
const CODEX_IMPORT_HOME_NAME: &str = "codex-imports";
const CODEX_IMPORT_OVERLAYS_DIR: &str = "overlays";
const SYNARA_CONFIG_SUPPRESSIONS_FILE: &str = "synara-config-suppressions-v1.json";
const SYNARA_MANAGED_CODEX_CONFIG_BEGIN: &str = "# >>> synara managed config >>>";
const SYNARA_MANAGED_CODEX_CONFIG_END: &str = "# <<< synara managed config <<<";
const SYNARA_MANAGED_CODEX_MCP_TABLE_HEADER: &str = "[mcp_servers.synara]";
const SYNARA_COMPETING_BROWSER_PLUGIN_SECTION_HEADERS: [&str; 3] = [
    "[plugins.\"browser@openai-bundled\"]",
    "[plugins.\"chrome@openai-bundled\"]",
    "[plugins.\"computer-use@openai-bundled\"]",
];
const MAX_CONFIG_SUPPRESSION_SECTIONS: usize = 32;
const MAX_CONFIG_SUPPRESSION_HEADER_LENGTH: usize = 256;
const CODEX_OVERLAY_SHARED_STATE_FILES: &[&str] = &["auth.json"];
const CODEX_ACCOUNT_PRIVATE_STATE_FILES: &[&str] = &["auth.json", "models_cache.json"];
const SYNARA_SHARED_CONTINUATION_LOCK_DIRECTORY: &str = ".synara-shared-continuation-v1.lock";
const SYNARA_SHARED_CONTINUATION_LOCK_OWNER_FILE: &str = "owner.json";
const SYNARA_SHARED_CONTINUATION_LOCK_QUARANTINE_INFIX: &str = ".quarantine-";
const SYNARA_SHARED_CONTINUATION_LOCK_TIMEOUT_MS: u64 = 10_000;
const SYNARA_SHARED_CONTINUATION_LOCK_POLL_MS: u64 = 25;
const SYNARA_SHARED_CONTINUATION_ORPHAN_LOCK_GRACE_MS: u64 = 2_000;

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
    while text.contains("//") {
        text = text.replace("//", "/");
    }
    while text.len() > 1 && text.ends_with('/') {
        text.pop();
    }
    if platform_is_windows(platform) {
        text.to_ascii_lowercase()
    } else {
        text
    }
}

fn strip_verbatim_prefix(text: &str) -> String {
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        text.to_string()
    }
}

fn resolved_logical_path(_platform: &str, value: &str) -> String {
    let mut path = PathBuf::from(value.trim());
    if !path.is_absolute()
        && let Ok(cwd) = std::env::current_dir()
    {
        path = cwd.join(path);
    }
    let text = path.to_string_lossy().replace('\\', "/");
    let mut text = text;
    while text.len() > 1 && text.ends_with('/') {
        text.pop();
    }
    text
}

fn resolved_paths_equal(platform: &str, left: &str, right: &str) -> bool {
    if left.trim().is_empty() || right.trim().is_empty() {
        return false;
    }
    resolved_logical_path(platform, left) == resolved_logical_path(platform, right)
}

fn resolve_codex_path_identity(platform: &str, value: &str) -> String {
    let mut path = PathBuf::from(value.trim());
    if !path.is_absolute()
        && let Ok(cwd) = std::env::current_dir()
    {
        path = cwd.join(path);
    }
    let fallback = path.clone();
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut candidate = path;
    loop {
        match fs::canonicalize(&candidate) {
            Ok(real) => {
                let stripped = strip_verbatim_prefix(&real.to_string_lossy());
                let mut rebuilt = PathBuf::from(stripped);
                for segment in missing.iter().rev() {
                    rebuilt.push(segment);
                }
                return normalized_location(platform, &rebuilt.to_string_lossy());
            }
            Err(_) => {
                let Some(parent) = candidate.parent() else {
                    return normalized_location(platform, &fallback.to_string_lossy());
                };
                if parent == candidate {
                    return normalized_location(platform, &fallback.to_string_lossy());
                }
                if let Some(name) = candidate.file_name() {
                    missing.push(name.to_os_string());
                }
                candidate = parent.to_path_buf();
            }
        }
    }
}

fn paths_reference_same_location(platform: &str, left: &str, right: &str) -> bool {
    if left.trim().is_empty() || right.trim().is_empty() {
        return false;
    }
    resolve_codex_path_identity(platform, left) == resolve_codex_path_identity(platform, right)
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

fn without_inherited_codex_import_home(
    platform: &str,
    mut env: Vec<(String, String)>,
) -> Vec<(String, String)> {
    let overlay = env_get(platform, &env, "CODEX_HOME")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let sqlite_home = env_get(platform, &env, "CODEX_SQLITE_HOME")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let (Some(overlay), Some(sqlite_home)) = (overlay, sqlite_home) else {
        return env;
    };
    let overlay_resolved = resolved_logical_path(platform, &overlay);
    let sqlite_resolved = resolved_logical_path(platform, &sqlite_home);
    let basename = |value: &str| value.rsplit('/').next().unwrap_or("").to_string();
    if basename(&sqlite_resolved) != CODEX_IMPORT_HOME_NAME {
        return env;
    }
    let parent = overlay_resolved
        .rsplit_once('/')
        .map(|(parent, _)| parent.to_string())
        .unwrap_or_default();
    if parent != format!("{sqlite_resolved}/{CODEX_IMPORT_OVERLAYS_DIR}") {
        return env;
    }
    let overlay_name = basename(&overlay_resolved);
    if overlay_name.len() != 64
        || !overlay_name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return env;
    }
    env_remove(platform, &mut env, "CODEX_HOME");
    env_remove(platform, &mut env, "CODEX_SQLITE_HOME");
    env
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
}

#[cfg(windows)]
#[repr(C)]
struct WinFileTime {
    low: u32,
    high: u32,
}

#[cfg(windows)]
#[repr(C)]
struct WinByHandleFileInformation {
    file_attributes: u32,
    creation_time: WinFileTime,
    last_access_time: WinFileTime,
    last_write_time: WinFileTime,
    volume_serial_number: u32,
    file_size_high: u32,
    file_size_low: u32,
    number_of_links: u32,
    file_index_high: u32,
    file_index_low: u32,
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFileInformationByHandle(
        handle: *mut core::ffi::c_void,
        info: *mut WinByHandleFileInformation,
    ) -> i32;
}

#[cfg(windows)]
fn win_handle_identity(handle: *mut core::ffi::c_void) -> Option<FileIdentity> {
    if handle.is_null() {
        return None;
    }
    let mut info: WinByHandleFileInformation = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    if ok == 0 {
        return None;
    }
    Some(FileIdentity {
        device: info.volume_serial_number as u64,
        inode: ((info.file_index_high as u64) << 32) | info.file_index_low as u64,
    })
}

#[cfg(windows)]
fn win_path_identity(path: &Path) -> Option<FileIdentity> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    let mut options = fs::OpenOptions::new();
    options
        .access_mode(0)
        .share_mode(7)
        .custom_flags(0x0200_0000);
    let file = options.open(path).ok()?;
    win_handle_identity(file.as_raw_handle() as *mut core::ffi::c_void)
}

fn path_identity_follow(path: &Path) -> Option<FileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::metadata(path).ok()?;
        Some(FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
    #[cfg(windows)]
    {
        win_path_identity(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

fn handle_file_identity(file: &fs::File) -> Option<FileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata().ok()?;
        Some(FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        win_handle_identity(file.as_raw_handle() as *mut core::ffi::c_void)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        None
    }
}

fn file_mode(metadata: &fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.mode() as u64
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() as u64
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = metadata;
        0
    }
}

fn prepared_metadata_matches(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    if left.file_type().is_file() != right.file_type().is_file()
        || left.file_type().is_dir() != right.file_type().is_dir()
        || left.file_type().is_symlink() != right.file_type().is_symlink()
    {
        return false;
    }
    if file_mode(left) != file_mode(right) || left.len() != right.len() {
        return false;
    }
    if left.modified().ok() != right.modified().ok() {
        return false;
    }
    if left.created().ok() != right.created().ok() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if left.dev() != right.dev()
            || left.ino() != right.ino()
            || left.ctime() != right.ctime()
            || left.ctime_nsec() != right.ctime_nsec()
        {
            return false;
        }
    }
    true
}

#[derive(Clone)]
enum PreparedHomeSource {
    Missing,
    Bound {
        canonical_home: PathBuf,
        identity: FileIdentity,
    },
}

fn bind_codex_prepared_home_source(
    path: &Path,
    require_real_directory: bool,
) -> Result<PreparedHomeSource, ()> {
    let initial = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PreparedHomeSource::Missing);
        }
        Err(_) => return Err(()),
    };
    let is_symlink = initial.file_type().is_symlink();
    if require_real_directory && is_symlink {
        return Err(());
    }
    if !initial.file_type().is_dir() && !is_symlink {
        return Err(());
    }
    let initial_link = if is_symlink {
        Some(fs::read_link(path).map_err(|_| ())?)
    } else {
        None
    };
    let canonical_home = fs::canonicalize(path).map_err(|_| ())?;
    let canonical_stat = fs::symlink_metadata(&canonical_home).map_err(|_| ())?;
    let final_logical = fs::symlink_metadata(path).map_err(|_| ())?;
    let final_link = if final_logical.file_type().is_symlink() {
        Some(fs::read_link(path).map_err(|_| ())?)
    } else {
        None
    };
    let logical_entry_is_stable =
        prepared_metadata_matches(&initial, &final_logical) && initial_link == final_link;
    let canonical_identity = path_identity_follow(&canonical_home).ok_or(())?;
    let logical_target_identity = path_identity_follow(path).ok_or(())?;
    let canonical_directory_is_stable = canonical_stat.file_type().is_dir()
        && !canonical_stat.file_type().is_symlink()
        && logical_target_identity == canonical_identity;
    if !logical_entry_is_stable || !canonical_directory_is_stable {
        return Err(());
    }
    Ok(PreparedHomeSource::Bound {
        canonical_home,
        identity: canonical_identity,
    })
}

fn assert_bound_home_identity(source: &PreparedHomeSource) -> Result<(), ()> {
    let PreparedHomeSource::Bound {
        canonical_home,
        identity,
    } = source
    else {
        return Ok(());
    };
    let current = fs::symlink_metadata(canonical_home).map_err(|_| ())?;
    if !current.file_type().is_dir()
        || current.file_type().is_symlink()
        || path_identity_follow(canonical_home) != Some(*identity)
    {
        return Err(());
    }
    Ok(())
}

fn assert_logical_home_matches_prepared_source(
    logical_home: &Path,
    source: &PreparedHomeSource,
) -> Result<(), ()> {
    match source {
        PreparedHomeSource::Missing => match fs::symlink_metadata(logical_home) {
            Ok(_) => Err(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(()),
        },
        PreparedHomeSource::Bound { identity, .. } => {
            assert_bound_home_identity(source)?;
            let target = fs::metadata(logical_home).map_err(|_| ())?;
            if !target.file_type().is_dir() || path_identity_follow(logical_home) != Some(*identity) {
                return Err(());
            }
            Ok(())
        }
    }
}

fn assert_prepared_auth_and_source_bindings_current(
    source_home: &str,
    source_home_source: &PreparedHomeSource,
    auth_home: &str,
    auth_source: &PreparedHomeSource,
) -> Result<(), ()> {
    assert_logical_home_matches_prepared_source(Path::new(source_home), source_home_source)?;
    assert_logical_home_matches_prepared_source(Path::new(auth_home), auth_source)?;
    Ok(())
}

fn prepared_homes_share_identity(left: &PreparedHomeSource, right: &PreparedHomeSource) -> bool {
    matches!(
        (left, right),
        (
            PreparedHomeSource::Bound { identity: left, .. },
            PreparedHomeSource::Bound { identity: right, .. },
        ) if left == right
    )
}

fn validate_codex_private_home_path(
    platform: &str,
    source_home: &str,
    private_home: &str,
) -> Result<(), ()> {
    if paths_reference_same_location(platform, source_home, private_home) {
        return Err(());
    }
    match fs::symlink_metadata(private_home) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                Err(())
            } else {
                Ok(())
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(()),
    }
}

fn assert_codex_private_auth_is_not_symlink(private_home: &Path) -> Result<(), ()> {
    let auth_path = private_home.join("auth.json");
    match fs::symlink_metadata(&auth_path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                Err(())
            } else {
                Ok(())
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(()),
    }
}

fn assert_prepared_home_identity(source: &PreparedHomeSource) -> Result<(), ()> {
    assert_bound_home_identity(source)
}

fn codex_path_basename(platform: &str, value: &str) -> String {
    let mut text = value.trim().to_string();
    if platform_is_windows(platform) {
        text = text.replace('\\', "/");
    }
    while text.len() > 1 && text.ends_with('/') {
        text.pop();
    }
    if text == "/" {
        return String::new();
    }
    text.rsplit('/').next().unwrap_or("").to_string()
}

fn shared_continuation_generation_is_valid(value: &str) -> bool {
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
            14 => {
                if !(b'1'..=b'5').contains(byte) {
                    return false;
                }
            }
            19 => {
                if !matches!(*byte, b'8' | b'9' | b'a' | b'b' | b'A' | b'B') {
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ParsedCodexSharedContinuationIdentity {
    V1 {
        source_identity: String,
    },
    V2 {
        generation: String,
        source_identity: String,
        private_import: bool,
    },
}

/// Upstream `parseCodexSharedContinuationIdentity`.
pub(crate) fn parse_codex_shared_continuation_identity(
    value: &str,
) -> Option<ParsedCodexSharedContinuationIdentity> {
    if value.is_empty() {
        return None;
    }
    if let Some(source_identity) = value.strip_prefix(CODEX_SHARED_CONTINUATION_V1_PREFIX) {
        return (!source_identity.is_empty()).then(|| {
            ParsedCodexSharedContinuationIdentity::V1 {
                source_identity: source_identity.to_string(),
            }
        });
    }
    let private_import = value.starts_with(CODEX_IMPORT_CONTINUATION_PREFIX);
    let prefix = if private_import {
        CODEX_IMPORT_CONTINUATION_PREFIX
    } else if value.starts_with(CODEX_SHARED_CONTINUATION_V2_PREFIX) {
        CODEX_SHARED_CONTINUATION_V2_PREFIX
    } else {
        return None;
    };
    let generation_start = prefix.len();
    let generation_end = value[generation_start..].find(':')? + generation_start;
    let generation = &value[generation_start..generation_end];
    let source_identity = &value[generation_end + 1..];
    if !shared_continuation_generation_is_valid(generation) || source_identity.is_empty() {
        return None;
    }
    Some(ParsedCodexSharedContinuationIdentity::V2 {
        generation: generation.to_ascii_lowercase(),
        source_identity: source_identity.to_string(),
        private_import,
    })
}

pub(crate) fn codex_shared_continuation_generation(identity: Option<&str>) -> Option<String> {
    match parse_codex_shared_continuation_identity(identity?)? {
        ParsedCodexSharedContinuationIdentity::V2 {
            generation, ..
        } => Some(generation),
        ParsedCodexSharedContinuationIdentity::V1 { .. } => None,
    }
}

/// Upstream `codexSharedContinuationIdentityIsSafeMigration`.
pub(crate) fn codex_shared_continuation_identity_is_safe_migration(
    persisted_identity: &str,
    current_identity: Option<&str>,
) -> bool {
    let Some(ParsedCodexSharedContinuationIdentity::V1 {
        source_identity: persisted_source,
    }) = parse_codex_shared_continuation_identity(persisted_identity)
    else {
        return false;
    };
    let Some(current_identity) = current_identity else {
        return false;
    };
    match parse_codex_shared_continuation_identity(current_identity) {
        Some(ParsedCodexSharedContinuationIdentity::V2 {
            source_identity,
            private_import,
            ..
        }) => !private_import && source_identity == persisted_source,
        _ => false,
    }
}

fn shared_continuation_entry_is_directory(entry_name: &str) -> bool {
    CODEX_SHARED_CONTINUATION_DIRECTORIES.contains(&entry_name)
}

fn optional_symlink_metadata(path: &Path) -> Result<Option<fs::Metadata>, ()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SharedContinuationGenerationMetadata {
    generation: String,
    migrated_from_version: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SharedContinuationGenerationState {
    Absent,
    Legacy,
    V2(SharedContinuationGenerationMetadata),
}

fn codex_path_dirname(value: &str) -> String {
    let path = Path::new(value);
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_string_lossy().into_owned(),
        Some(_) => ".".to_string(),
        None => value.to_string(),
    }
}

fn resolve_synara_codex_home_overlay_path(
    platform: &str,
    env: &[(String, String)],
    source_home: &str,
    account_segment: Option<&str>,
) -> String {
    let runtime_home = env_get(platform, env, "SYNARA_HOME")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let overlay_root = runtime_home.unwrap_or_else(|| {
        Path::new(&codex_path_dirname(source_home))
            .join(".synara")
            .join("runtime")
            .to_string_lossy()
            .into_owned()
    });
    let mut overlay_home = Path::new(&overlay_root).join(SYNARA_CODEX_HOME_OVERLAY_DIR);
    if let Some(segment) = account_segment {
        overlay_home = overlay_home
            .join(SYNARA_CODEX_HOME_ACCOUNT_OVERLAYS_DIR)
            .join(segment);
    }
    overlay_home.to_string_lossy().into_owned()
}

fn parse_shared_continuation_v2_marker(
    platform: &str,
    source_home: &str,
    content: &[u8],
) -> Result<SharedContinuationGenerationMetadata, ()> {
    let value: Value = serde_json::from_slice(content).map_err(|_| ())?;
    let marker = value.as_object().ok_or(())?;
    let source_identity = resolve_codex_path_identity(platform, source_home);
    let generation = marker
        .get("generation")
        .and_then(Value::as_str)
        .filter(|value| shared_continuation_generation_is_valid(value))
        .map(str::to_ascii_lowercase);
    let migrated = marker.get("migratedFromVersion");
    let migrated_is_valid = migrated.is_none() || migrated.and_then(Value::as_u64) == Some(1);
    if marker.get("version").and_then(Value::as_u64)
        != Some(CODEX_SHARED_CONTINUATION_MARKER_VERSION)
        || marker.get("sourceHomeIdentity").and_then(Value::as_str)
            != Some(source_identity.as_str())
        || generation.is_none()
        || !migrated_is_valid
    {
        return Err(());
    }
    Ok(SharedContinuationGenerationMetadata {
        generation: generation.unwrap_or_default(),
        migrated_from_version: if migrated.and_then(Value::as_u64) == Some(1) {
            Some(1)
        } else {
            None
        },
    })
}

fn read_regular_shared_continuation_file(path: &Path) -> Result<Option<String>, ()> {
    let Some(stat) = optional_symlink_metadata(path)? else {
        return Ok(None);
    };
    if stat.file_type().is_symlink() || !stat.file_type().is_file() {
        return Err(());
    }
    match fs::read(path) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

fn read_shared_continuation_v2_marker(
    platform: &str,
    source_home: &str,
) -> Result<Option<SharedContinuationGenerationMetadata>, ()> {
    let marker_path = Path::new(source_home).join(CODEX_SHARED_CONTINUATION_MARKER_FILE);
    let Some(content) = read_regular_shared_continuation_file(&marker_path)? else {
        return Ok(None);
    };
    parse_shared_continuation_v2_marker(platform, source_home, content.as_bytes()).map(Some)
}

fn read_legacy_shared_continuation_marker(
    platform: &str,
    source_home: &str,
) -> Result<bool, ()> {
    let marker_path = Path::new(source_home).join(CODEX_LEGACY_SHARED_CONTINUATION_MARKER_FILE);
    let Some(content) = read_regular_shared_continuation_file(&marker_path)? else {
        return Ok(false);
    };
    let Ok(value) = serde_json::from_str::<Value>(&content) else {
        return Err(());
    };
    let source_identity = resolve_codex_path_identity(platform, source_home);
    if value.get("version").and_then(Value::as_u64) == Some(1)
        && value.get("sourceHomeIdentity").and_then(Value::as_str)
            == Some(source_identity.as_str())
    {
        return Ok(true);
    }
    Err(())
}

fn read_shared_continuation_generation_state(
    platform: &str,
    source_home: &str,
) -> Result<SharedContinuationGenerationState, ()> {
    if let Some(marker) = read_shared_continuation_v2_marker(platform, source_home)? {
        return Ok(SharedContinuationGenerationState::V2(marker));
    }
    if read_legacy_shared_continuation_marker(platform, source_home)? {
        return Ok(SharedContinuationGenerationState::Legacy);
    }
    if let Some(marker) = read_shared_continuation_v2_marker(platform, source_home)? {
        return Ok(SharedContinuationGenerationState::V2(marker));
    }
    Ok(SharedContinuationGenerationState::Absent)
}

fn assert_required_shared_continuation_entries_prepared(source_home: &str) -> Result<(), ()> {
    for entry_name in CODEX_SHARED_CONTINUATION_DIRECTORIES
        .iter()
        .copied()
        .chain(CODEX_SHARED_CONTINUATION_FILES.iter().copied())
    {
        let entry_path = Path::new(source_home).join(entry_name);
        let Some(stat) = optional_symlink_metadata(&entry_path)? else {
            return Err(());
        };
        let matches = if shared_continuation_entry_is_directory(entry_name) {
            stat.file_type().is_dir()
        } else {
            stat.file_type().is_file()
        };
        if !matches {
            return Err(());
        }
    }
    Ok(())
}

fn resolved_symlink_target(platform: &str, link_path: &Path) -> Result<String, ()> {
    let target = fs::read_link(link_path).map_err(|_| ())?;
    let target_text = target.to_string_lossy();
    let resolved = if path_is_absolute(platform, &target_text) {
        target
    } else {
        link_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(target)
    };
    Ok(resolved.to_string_lossy().into_owned())
}

fn codex_overlay_entries_share_continuation_state(
    platform: &str,
    source_home: &Path,
    overlay_home: &Path,
) -> Result<bool, ()> {
    for entry_name in CODEX_SHARED_CONTINUATION_DIRECTORIES
        .iter()
        .copied()
        .chain(CODEX_SHARED_CONTINUATION_FILES.iter().copied())
    {
        let source_entry = source_home.join(entry_name);
        let overlay_entry = overlay_home.join(entry_name);
        let Some(source_metadata) = optional_symlink_metadata(&source_entry)? else {
            return Ok(false);
        };
        let source_has_expected_type = if shared_continuation_entry_is_directory(entry_name) {
            source_metadata.file_type().is_dir()
        } else {
            source_metadata.file_type().is_file()
        };
        if !source_has_expected_type {
            return Ok(false);
        }
        let Some(overlay_metadata) = optional_symlink_metadata(&overlay_entry)? else {
            return Ok(false);
        };
        if !overlay_metadata.file_type().is_symlink() {
            return Ok(false);
        }
        let resolved_target = resolved_symlink_target(platform, &overlay_entry)?;
        if !paths_reference_same_location(
            platform,
            &resolved_target,
            &source_entry.to_string_lossy(),
        ) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn selected_codex_overlay_shares_continuation_state(
    platform: &str,
    source_home: &str,
    overlay_home: &str,
) -> Result<bool, ()> {
    if paths_reference_same_location(platform, source_home, overlay_home) {
        return Ok(true);
    }
    codex_overlay_entries_share_continuation_state(
        platform,
        Path::new(source_home),
        Path::new(overlay_home),
    )
}

fn read_prepared_shared_codex_continuation_generation(
    platform: &str,
    source_home: &str,
) -> Option<String> {
    let state = read_shared_continuation_generation_state(platform, source_home).ok()?;
    let SharedContinuationGenerationState::V2(marker) = state else {
        return None;
    };
    assert_required_shared_continuation_entries_prepared(source_home).ok()?;
    Some(marker.generation)
}

fn read_source_config_for_continuation(source_home: &str) -> Result<String, ()> {
    let config_path = Path::new(source_home).join("config.toml");
    match fs::read(&config_path) {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(_) => Err(()),
    }
}

struct CodexSharedContinuationInput<'a> {
    platform: &'a str,
    env: &'a [(String, String)],
    home_dir: &'a str,
    home_path: Option<&'a str>,
    shadow_home_path: Option<&'a str>,
    account_id: Option<&'a str>,
    explicit_codex_home: bool,
    explicit_codex_sqlite_home: bool,
    codex_import_home: Option<&'a str>,
}

/// Upstream `readCodexSharedContinuationGeneration`. Returns the durable shared
/// continuation generation only when the selected Codex overlay is proven to
/// share the prepared source continuation store. The import home is read
/// directly without consulting the selected account environment. Every damaged
/// or ambiguous layout fails closed by returning `None`.
fn read_codex_shared_continuation_generation(
    input: &CodexSharedContinuationInput<'_>,
) -> Option<String> {
    let platform = input.platform;
    if let Some(codex_import_home) = input.codex_import_home.filter(|value| !value.is_empty()) {
        return read_prepared_shared_codex_continuation_generation(platform, codex_import_home);
    }
    let env = resolve_codex_process_source_environment(
        platform,
        input.env.to_vec(),
        input.home_dir,
        input.home_path.is_some_and(|value| !value.trim().is_empty()),
        input
            .shadow_home_path
            .is_some_and(|value| !value.trim().is_empty()),
        input.account_id,
        input.explicit_codex_home,
        input.explicit_codex_sqlite_home,
    );
    let source_home = resolve_base_codex_home(platform, &env, input.home_dir, input.home_path);
    let shadow_home = input
        .shadow_home_path
        .filter(|value| !value.is_empty())
        .map(|value| resolve_base_codex_home(platform, &env, input.home_dir, Some(value)));
    let account_segment = codex_overlay_account_segment(
        input.account_id.unwrap_or(""),
        &source_home,
        shadow_home.as_deref(),
    );
    let overlay_home = resolve_synara_codex_home_overlay_path(
        platform,
        &env,
        &source_home,
        account_segment.as_deref(),
    );
    let result = (|| -> Result<Option<String>, ()> {
        let source_config = read_source_config_for_continuation(&source_home)?;
        assert_codex_sqlite_home_matches_source(platform, &source_config, &source_home)?;
        let Some(generation) =
            read_prepared_shared_codex_continuation_generation(platform, &source_home)
        else {
            return Ok(None);
        };
        if !selected_codex_overlay_shares_continuation_state(
            platform,
            &source_home,
            &overlay_home,
        )? {
            return Ok(None);
        }
        Ok(Some(generation))
    })();
    result.unwrap_or(None)
}

fn resolve_codex_import_overlay_path(import_home: &str, source_home: &str, auth_home: &str) -> String {
    let source_config = Path::new(source_home).join("config.toml");
    let auth_file = Path::new(auth_home).join("auth.json");
    let mut hasher = Sha256::new();
    hasher.update(source_config.to_string_lossy().as_bytes());
    hasher.update([0u8]);
    hasher.update(auth_file.to_string_lossy().as_bytes());
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Path::new(import_home)
        .join(CODEX_IMPORT_OVERLAYS_DIR)
        .join(hex)
        .to_string_lossy()
        .into_owned()
}

/// Upstream `resolveActiveCodexHomeWritePath`: the CODEX_HOME that the app-server
/// actually writes under for the resolved environment. The import path keeps
/// its own private overlay keyed by source config and authoritative auth path.
fn resolve_active_codex_home_write_path(
    platform: &str,
    env: &[(String, String)],
    home_dir: &str,
    home_path: Option<&str>,
    shadow_home_path: Option<&str>,
    account_id: Option<&str>,
    codex_import_home: Option<&str>,
) -> String {
    let source = resolve_base_codex_home(platform, env, home_dir, home_path);
    let shadow = shadow_home_path
        .filter(|value| !value.is_empty())
        .map(|value| resolve_base_codex_home(platform, env, home_dir, Some(value)));
    let segment = codex_overlay_account_segment(
        account_id.unwrap_or("").trim(),
        &source,
        shadow.as_deref(),
    );
    let overlay = resolve_synara_codex_home_overlay_path(
        platform,
        env,
        &source,
        segment.as_deref(),
    );
    if let Some(import_home) = codex_import_home.filter(|value| !value.is_empty()) {
        let ambient = resolve_base_codex_home(platform, env, home_dir, None);
        let dedicated = home_path
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .is_some()
            && !paths_reference_same_location(platform, &source, &ambient);
        let auth_home = shadow.unwrap_or_else(|| {
            if segment.is_some() && !dedicated {
                overlay.clone()
            } else {
                source.clone()
            }
        });
        return resolve_codex_import_overlay_path(import_home, &source, &auth_home);
    }
    if resolved_logical_path(platform, &source) == resolved_logical_path(platform, &overlay) {
        source
    } else {
        overlay
    }
}

fn resolve_codex_continuation_environment(
    input: &CodexSharedContinuationInput<'_>,
) -> Vec<(String, String)> {
    resolve_codex_process_source_environment(
        input.platform,
        input.env.to_vec(),
        input.home_dir,
        input.home_path.is_some_and(|value| !value.trim().is_empty()),
        input
            .shadow_home_path
            .is_some_and(|value| !value.trim().is_empty()),
        input.account_id,
        input.explicit_codex_home,
        input.explicit_codex_sqlite_home,
    )
}

/// Normalized Codex continuation input built from provider start options,
/// mirroring the fields upstream passes from `codexContinuationInput` into
/// overlay preparation and `providerContinuationIdentity`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexContinuationPreparationInput {
    pub env: Vec<(String, String)>,
    pub explicit_provider_environment: Option<Vec<(String, String)>>,
    pub explicit_codex_home: bool,
    pub explicit_codex_sqlite_home: bool,
    pub home_path: Option<String>,
    pub shadow_home_path: Option<String>,
    pub account_id: Option<String>,
    pub codex_import_home: Option<String>,
    pub expected_shared_continuation_generation: Option<String>,
    pub allow_legacy_shared_continuation_migration: bool,
}

fn provider_environment_option_from_instance(
    instance: &crate::provider_instances::ResolvedInstance,
) -> Option<Value> {
    let profile_dir = instance
        .config
        .get("profileDir")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let mut map = Map::new();
    for (key, value) in &instance.environment {
        map.insert(key.clone(), json!(value));
    }
    for (key, value) in
        crate::provider_instances::profile_directory_environment(&instance.driver, profile_dir)
    {
        map.insert(key, json!(value));
    }
    (instance.has_environment || !map.is_empty()).then_some(Value::Object(map))
}

fn normalized_binary_path_override_for_driver(
    driver: &str,
    value: Option<&str>,
) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let default_binary = match driver {
        "codex" => "codex",
        "claudeAgent" => "claude",
        _ => "",
    };
    (trimmed != default_binary).then(|| trimmed.to_string())
}

/// Upstream `providerStartOptionsFromInstance` for `codex`.
pub(crate) fn codex_provider_start_options(
    instance: &crate::provider_instances::ResolvedInstance,
) -> Option<Value> {
    if instance.driver != "codex" {
        return None;
    }
    let config = &instance.config;
    let profile_dir = trim_config_string(config, "profileDir").unwrap_or_default();
    let environment = provider_environment_option_from_instance(instance);
    let binary_path = normalized_binary_path_override_for_driver(
        "codex",
        config.get("binaryPath").and_then(Value::as_str),
    );
    let home_path = trim_config_string(config, "homePath")
        .or_else(|| (!profile_dir.is_empty()).then_some(profile_dir));
    let shadow_home_path = trim_config_string(config, "shadowHomePath");
    let account_id = trim_config_string(config, "accountId").or_else(|| {
        if instance.is_default || shadow_home_path.is_some() {
            None
        } else {
            Some(instance.instance_id.clone())
        }
    });
    if binary_path.is_none()
        && home_path.is_none()
        && shadow_home_path.is_none()
        && account_id.is_none()
        && environment.is_none()
    {
        return None;
    }
    let mut codex = Map::new();
    if let Some(environment) = environment {
        codex.insert("environment".into(), environment);
    }
    if let Some(binary_path) = binary_path {
        codex.insert("binaryPath".into(), Value::String(binary_path));
    }
    if let Some(home_path) = home_path {
        codex.insert("homePath".into(), Value::String(home_path));
    }
    if let Some(shadow_home_path) = shadow_home_path {
        codex.insert("shadowHomePath".into(), Value::String(shadow_home_path));
    }
    if let Some(account_id) = account_id {
        codex.insert("accountId".into(), Value::String(account_id));
    }
    Some(json!({ "codex": Value::Object(codex) }))
}

fn codex_options_provider_environment(
    options: Option<&Value>,
) -> (Option<Vec<(String, String)>>, bool, bool) {
    let Some(environment) = options
        .and_then(|value| value.get("codex"))
        .and_then(Value::as_object)
        .and_then(|codex| codex.get("environment"))
        .and_then(Value::as_object)
    else {
        return (None, false, false);
    };
    let explicit_codex_home = environment.contains_key("CODEX_HOME");
    let explicit_codex_sqlite_home = environment.contains_key("CODEX_SQLITE_HOME");
    let entries = environment
        .iter()
        .filter_map(|(key, value)| {
            value
                .as_str()
                .map(|value| (key.clone(), value.to_string()))
        })
        .collect();
    (
        Some(entries),
        explicit_codex_home,
        explicit_codex_sqlite_home,
    )
}

/// Normalize provider start options into upstream `codexContinuationInput`:
/// the inherited import-home override is removed before the explicit provider
/// environment is layered over the base environment, and only truthy option
/// fields participate.
pub(crate) fn codex_continuation_input_from_options(
    platform: &str,
    base_env: &[(String, String)],
    home_dir: &str,
    options: Option<&Value>,
    codex_import_home: Option<&str>,
) -> CodexContinuationPreparationInput {
    let codex = options
        .and_then(|value| value.get("codex"))
        .and_then(Value::as_object);
    let option_string = |key: &str| {
        codex
            .and_then(|map| map.get(key))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let home_path = option_string("homePath");
    let shadow_home_path = option_string("shadowHomePath");
    let account_id = option_string("accountId");
    let (explicit_provider_environment, explicit_codex_home, explicit_codex_sqlite_home) =
        codex_options_provider_environment(options);
    let mut env = without_inherited_codex_import_home(platform, base_env.to_vec());
    if let Some(entries) = &explicit_provider_environment {
        for (key, value) in entries {
            env_set(platform, &mut env, key, value.clone());
        }
    }
    let env = resolve_codex_process_source_environment(
        platform,
        env,
        home_dir,
        home_path
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty()),
        shadow_home_path
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty()),
        account_id.as_deref(),
        explicit_codex_home,
        explicit_codex_sqlite_home,
    );
    CodexContinuationPreparationInput {
        env,
        explicit_provider_environment,
        explicit_codex_home,
        explicit_codex_sqlite_home,
        home_path,
        shadow_home_path,
        account_id,
        codex_import_home: codex_import_home
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        expected_shared_continuation_generation: None,
        allow_legacy_shared_continuation_migration: false,
    }
}

fn codex_continuation_source_identity(
    platform: &str,
    home_dir: &str,
    input: &CodexContinuationPreparationInput,
) -> String {
    let source_home = resolve_base_codex_home(
        platform,
        &input.env,
        home_dir,
        input.home_path.as_deref(),
    );
    match input
        .codex_import_home
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        Some(import_home) => serde_json::to_string(&json!([
            resolve_codex_path_identity(platform, import_home),
            resolve_codex_path_identity(platform, &source_home),
        ]))
        .unwrap_or_default(),
        None => resolve_codex_path_identity(platform, &source_home),
    }
}

/// Upstream `prepareProviderContinuationIdentity` input selection without
/// performing overlay mutation: derive the normalized continuation input and
/// the expected generation or legacy-migration requirement that upstream
/// passes to prepared-source overlay preparation.
pub(crate) fn codex_continuation_preparation_input(
    platform: &str,
    base_env: &[(String, String)],
    home_dir: &str,
    options: Option<&Value>,
    persisted_identity: Option<&str>,
    codex_import_home: Option<&str>,
) -> Result<CodexContinuationPreparationInput, String> {
    let mut input = codex_continuation_input_from_options(
        platform,
        base_env,
        home_dir,
        options,
        codex_import_home,
    );
    let persisted = persisted_identity
        .filter(|value| !value.is_empty())
        .and_then(parse_codex_shared_continuation_identity);
    let candidate_source_identity =
        codex_continuation_source_identity(platform, home_dir, &input);
    if input.codex_import_home.is_some()
        && !matches!(
            &persisted,
            Some(ParsedCodexSharedContinuationIdentity::V2 {
                private_import: true,
                source_identity,
                ..
            }) if source_identity == &candidate_source_identity
        )
    {
        return Err(
            "Synara's Codex import storage changed. Restore it before resuming.".to_string(),
        );
    }
    if let Some(persisted) = &persisted {
        let source_matches = match persisted {
            ParsedCodexSharedContinuationIdentity::V1 { source_identity }
            | ParsedCodexSharedContinuationIdentity::V2 { source_identity, .. } => {
                source_identity == &candidate_source_identity
            }
        };
        if source_matches {
            match persisted {
                ParsedCodexSharedContinuationIdentity::V1 { .. } => {
                    input.allow_legacy_shared_continuation_migration = true;
                }
                ParsedCodexSharedContinuationIdentity::V2 { generation, .. } => {
                    input.expected_shared_continuation_generation = Some(generation.clone());
                }
            }
        }
    }
    Ok(input)
}

fn codex_continuation_identity_resolved<'a>(
    platform: &'a str,
    home_dir: &'a str,
    env: &'a [(String, String)],
    home_path: Option<&'a str>,
    shadow_home_path: Option<&'a str>,
    account_id: Option<&'a str>,
    explicit_codex_home: bool,
    explicit_codex_sqlite_home: bool,
    codex_import_home: Option<&'a str>,
) -> Option<String> {
    let source_home = resolve_base_codex_home(platform, env, home_dir, home_path);
    if let Some(import_home) = codex_import_home.filter(|value| !value.is_empty()) {
        let generation =
            read_prepared_shared_codex_continuation_generation(platform, import_home)?;
        let storage = serde_json::to_string(&json!([
            resolve_codex_path_identity(platform, import_home),
            resolve_codex_path_identity(platform, &source_home),
        ]))
        .ok()?;
        return Some(format!("{CODEX_IMPORT_CONTINUATION_PREFIX}{generation}:{storage}"));
    }
    let resolved_input = CodexSharedContinuationInput {
        platform,
        env,
        home_dir,
        home_path,
        shadow_home_path,
        account_id,
        explicit_codex_home,
        explicit_codex_sqlite_home,
        codex_import_home: None,
    };
    if let Some(generation) = read_codex_shared_continuation_generation(&resolved_input) {
        return Some(format!(
            "{CODEX_SHARED_CONTINUATION_V2_PREFIX}{generation}:{}",
            resolve_codex_path_identity(platform, &source_home)
        ));
    }
    let overlay_home = resolve_active_codex_home_write_path(
        platform,
        env,
        home_dir,
        home_path,
        shadow_home_path,
        account_id,
        None,
    );
    Some(format!(
        "codex:overlay-v1:{}",
        resolve_codex_path_identity(platform, &overlay_home)
    ))
}

/// Upstream `providerContinuationIdentity` for Codex. A prepared shared source
/// resolves to its verified generation even when the selected environment only
/// carries an inherited parent overlay; the overlay fallback remains per-account
/// until shared preparation succeeds. The Codex import path reads the prepared
/// import store directly and refuses an unverified generation.
fn codex_continuation_identity_for_input(
    input: &CodexSharedContinuationInput<'_>,
) -> Option<String> {
    let env = resolve_codex_continuation_environment(input);
    codex_continuation_identity_resolved(
        input.platform,
        input.home_dir,
        &env,
        input.home_path,
        input.shadow_home_path,
        input.account_id,
        input.explicit_codex_home,
        input.explicit_codex_sqlite_home,
        input.codex_import_home,
    )
}

/// Upstream `providerContinuationIdentity("codex", options, codexImportHome)`.
/// Identity, home/shadow/account selection, and environment normalization are
/// driven only by the merged provider options and the ambient environment.
pub(crate) fn codex_continuation_identity(
    platform: &str,
    base_env: &[(String, String)],
    home_dir: &str,
    options: Option<&Value>,
    codex_import_home: Option<&str>,
) -> Option<String> {
    let input = codex_continuation_input_from_options(
        platform,
        base_env,
        home_dir,
        options,
        codex_import_home,
    );
    codex_continuation_identity_resolved(
        platform,
        home_dir,
        &input.env,
        input.home_path.as_deref(),
        input.shadow_home_path.as_deref(),
        input.account_id.as_deref(),
        input.explicit_codex_home,
        input.explicit_codex_sqlite_home,
        input.codex_import_home.as_deref(),
    )
}

/// Resolve a Codex continuation identity from the current provider instance and
/// process environment, mirroring upstream `providerStartOptionsFromInstance`
/// followed by `providerContinuationIdentity`.
pub(crate) fn codex_continuation_identity_for_instance(
    platform: &str,
    base_env: &[(String, String)],
    home_dir: &str,
    instance: &crate::provider_instances::ResolvedInstance,
) -> Option<String> {
    if instance.driver != "codex" {
        return None;
    }
    let options = codex_provider_start_options(instance);
    codex_continuation_identity(platform, base_env, home_dir, options.as_ref(), None)
}

/// Upstream `providerStartOptionsFromInstance` for `claudeAgent`, limited to
/// the start options that define a native Claude storage boundary. The result
/// is the wrapped `{ "claudeAgent": { ... } }` start-options document used for
/// persistence and launch-equality checks, or `None` when the instance
/// exposes no start options at all.
pub(crate) fn claude_provider_start_options(
    instance: &crate::provider_instances::ResolvedInstance,
) -> Option<Value> {
    if instance.driver != "claudeAgent" {
        return None;
    }
    let config = &instance.config;
    let binary_path = trim_config_string(config, "binaryPath").filter(|value| value != "claude");
    let home_path = trim_config_string(config, "homePath");
    let config_dir = trim_config_string(config, "configDir")
        .or_else(|| trim_config_string(config, "profileDir"));
    let secure_storage_dir = trim_config_string(config, "secureStorageDir");
    let environment_present = instance.has_environment
        || !instance.environment.is_empty()
        || config_dir.is_some()
        || secure_storage_dir.is_some();
    let mut claude = Map::new();
    if environment_present {
        let mut environment = Map::new();
        for (key, value) in &instance.environment {
            environment.insert(key.clone(), Value::String(value.clone()));
        }
        if let Some(config_dir) = config_dir.as_deref() {
            environment.insert(
                "CLAUDE_CONFIG_DIR".to_string(),
                Value::String(config_dir.to_string()),
            );
        }
        if let Some(dir) = secure_storage_dir.as_deref() {
            environment.insert(
                "CLAUDE_SECURESTORAGE_CONFIG_DIR".to_string(),
                Value::String(dir.to_string()),
            );
        }
        claude.insert("environment".to_string(), Value::Object(environment));
    }
    if let Some(binary_path) = binary_path {
        claude.insert("binaryPath".to_string(), Value::String(binary_path));
    }
    if let Some(home_path) = home_path {
        claude.insert("homePath".to_string(), Value::String(home_path));
    }
    if claude.is_empty() {
        None
    } else {
        Some(json!({ "claudeAgent": Value::Object(claude) }))
    }
}

/// Upstream `providerContinuationIdentity` for `claudeAgent`. An explicit
/// `homePath` deliberately drops an inherited `CLAUDE_CONFIG_DIR`; without
/// one the final merged environment remains authoritative. Both the home and
/// a configured Claude root expand account-home shorthand relative to their
/// effective base home, then resolve through the shared canonical path
/// identity.
pub(crate) fn claude_continuation_identity(
    platform: &str,
    base_env: &[(String, String)],
    home_dir: &str,
    options: Option<&Value>,
) -> String {
    format!(
        "claudeAgent:{}",
        resolve_codex_path_identity(
            platform,
            &claude_storage_root_path(platform, base_env, home_dir, options)
        )
    )
}

/// The Claude storage root before canonical path identity: an explicit
/// `homePath` deliberately drops an inherited `CLAUDE_CONFIG_DIR`; without
/// one the final merged environment remains authoritative. Both the home and
/// a configured Claude root expand account-home shorthand relative to their
/// effective base home.
pub(crate) fn claude_storage_root_path(
    platform: &str,
    base_env: &[(String, String)],
    home_dir: &str,
    options: Option<&Value>,
) -> String {
    let claude = options.and_then(|value| value.get("claudeAgent"));
    let home_path = claude
        .and_then(|value| value.get("homePath"))
        .and_then(Value::as_str);
    let start_environment: Vec<(String, String)> = claude
        .and_then(|value| value.get("environment"))
        .and_then(Value::as_object)
        .map(|environment| {
            environment
                .iter()
                .filter_map(|(key, value)| {
                    value
                        .as_str()
                        .map(|value| (key.clone(), value.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut env = base_env.to_vec();
    for (key, value) in &start_environment {
        env_set(platform, &mut env, key, value.clone());
    }
    let explicit_home = home_path.map(str::trim).filter(|value| !value.is_empty());
    let configured_root = if explicit_home.is_some() {
        env_get(platform, &start_environment, "CLAUDE_CONFIG_DIR")
    } else {
        env_get(platform, &env, "CLAUDE_CONFIG_DIR")
    }
    .map(str::trim)
    .filter(|value| !value.is_empty())
    .map(str::to_string);
    let effective_home = match explicit_home {
        Some(home) => expand_account_home(home, home_dir),
        None => env_get(platform, &env, "HOME")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| home_dir.to_string()),
    };
    match configured_root {
        Some(root) => expand_account_home(&root, &effective_home),
        None => Path::new(&effective_home)
            .join(".claude")
            .to_string_lossy()
            .into_owned(),
    }
}

/// Resolve a Claude continuation identity from the current provider instance
/// and process environment, mirroring upstream `providerStartOptionsFromInstance`
/// followed by `providerContinuationIdentity`.
pub(crate) fn claude_continuation_identity_for_instance(
    platform: &str,
    base_env: &[(String, String)],
    home_dir: &str,
    instance: &crate::provider_instances::ResolvedInstance,
) -> Option<String> {
    if instance.driver != "claudeAgent" {
        return None;
    }
    let options = claude_provider_start_options(instance);
    Some(claude_continuation_identity(
        platform,
        base_env,
        home_dir,
        options.as_ref(),
    ))
}

/// Continuation-owning Claude launch options: behavior-only settings and the
/// default `claude` executable name do not distinguish a native session store.
pub(crate) fn claude_continuation_owning_options(options: Option<&Value>) -> Option<Value> {
    let claude = options?.get("claudeAgent")?.as_object()?;
    let mut owning = Map::new();
    for (key, value) in claude {
        match key.as_str() {
            "enableArtifacts" | "maxThinkingTokens" | "permissionMode" => continue,
            "binaryPath" => {
                let default_executable = value
                    .as_str()
                    .map(str::trim)
                    .is_none_or(|path| path.is_empty() || path == "claude");
                if default_executable {
                    continue;
                }
                owning.insert(key.clone(), value.clone());
            }
            _ => {
                owning.insert(key.clone(), value.clone());
            }
        }
    }
    if owning.is_empty() {
        None
    } else {
        Some(Value::Object(owning))
    }
}

const PROVIDER_OPTIONS_FINGERPRINT_HMAC_SECRET: &str = "provider-options-fingerprint-hmac-key";

/// Upstream `credentialsFingerprintForProvider`: the fingerprint protects
/// resume decisions from credential-only environment changes without ever
/// persisting the secret values themselves.
pub(crate) fn credentials_fingerprint_for_provider(
    provider: &str,
    options: Option<&Value>,
) -> Option<String> {
    let provider_options = options?.get(provider)?.as_object()?;
    let mut environment_entries: Vec<(String, String)> = provider_options
        .get("environment")
        .and_then(Value::as_object)
        .map(|environment| {
            environment
                .iter()
                .filter_map(|(key, value)| {
                    value
                        .as_str()
                        .map(|value| (key.clone(), value.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    environment_entries.sort_by(|(left, _), (right, _)| left.cmp(right));
    let server_password = provider_options
        .get("serverPassword")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    if environment_entries.is_empty() && server_password.is_none() {
        return None;
    }
    let payload = json!({
        "environment": environment_entries
            .iter()
            .map(|(key, value)| json!([key, value]))
            .collect::<Vec<_>>(),
        "serverPassword": server_password,
    });
    let message = serde_json::to_string(&payload).ok()?;
    let key = provider_fingerprint_hmac_key()?;
    let digest = crate::auth_sessions::hmac_sha256(&key, message.as_bytes());
    Some(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn provider_fingerprint_hmac_key() -> Option<Vec<u8>> {
    static KEY_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    let _guard = KEY_LOCK
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .ok()?;
    crate::server_secrets::get_or_create_secret(PROVIDER_OPTIONS_FINGERPRINT_HMAC_SECRET).ok()
}

pub(crate) fn current_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(windows) {
        "win32"
    } else {
        "unknown"
    }
}

/// Upstream `isCodexSharedContinuationStatePrepared`.
fn is_codex_shared_continuation_state_prepared(
    input: &CodexSharedContinuationInput<'_>,
) -> bool {
    read_codex_shared_continuation_generation(input).is_some()
}

/// Upstream `resolveCodexProcessSourceEnvironment`: a nested default instance
/// inherits the parent's generated CODEX_HOME and the real CODEX_SQLITE_HOME.
/// Recognize only a fully prepared shared overlay, and never reinterpret
/// explicitly selected homes, account homes, or a parent's independent private
/// auth. The marker, continuation entries, and auth link must all prove the
/// overlay still shares the source home. Anything unknown or damaged keeps the
/// inherited environment unchanged so existing guards stay authoritative.
fn recognized_inherited_codex_source_home(
    platform: &str,
    overlay_home: &str,
    source_home: &str,
) -> Result<String, ()> {
    if paths_reference_same_location(platform, overlay_home, source_home) {
        return Err(());
    }
    let overlay = bind_codex_prepared_home_source(Path::new(overlay_home), true)?;
    let source = bind_codex_prepared_home_source(Path::new(source_home), true)?;
    let (
        PreparedHomeSource::Bound {
            canonical_home: overlay_canonical,
            ..
        },
        PreparedHomeSource::Bound {
            canonical_home: source_canonical,
            ..
        },
    ) = (&overlay, &source)
    else {
        return Err(());
    };
    if read_prepared_home_file_snapshot(&overlay, "config.toml")?.is_none() {
        return Err(());
    }
    let marker_bytes =
        read_prepared_home_file_snapshot(&source, CODEX_SHARED_CONTINUATION_MARKER_FILE)?
            .ok_or(())?;
    parse_shared_continuation_v2_marker(platform, source_home, &marker_bytes)?;
    let source_identity = resolve_codex_path_identity(platform, source_home);
    if !codex_overlay_entries_share_continuation_state(platform, source_canonical, overlay_canonical)?
    {
        return Err(());
    }
    let source_auth = optional_symlink_metadata(&source_canonical.join("auth.json"))?;
    let overlay_auth = optional_symlink_metadata(&overlay_canonical.join("auth.json"))?;
    if source_auth.is_some() || overlay_auth.is_some() {
        let source_auth_is_file = source_auth
            .as_ref()
            .is_some_and(|metadata| metadata.file_type().is_file());
        let overlay_auth_is_link = overlay_auth
            .as_ref()
            .is_some_and(|metadata| metadata.file_type().is_symlink());
        if !source_auth_is_file
            || !overlay_auth_is_link
            || !paths_reference_same_location(
                platform,
                &source_canonical.join("auth.json").to_string_lossy(),
                &overlay_canonical.join("auth.json").to_string_lossy(),
            )
        {
            return Err(());
        }
    }
    assert_logical_home_matches_prepared_source(Path::new(overlay_home), &overlay)?;
    assert_logical_home_matches_prepared_source(Path::new(source_home), &source)?;
    Ok(source_identity)
}

fn resolve_codex_process_source_environment(
    platform: &str,
    env: Vec<(String, String)>,
    home_dir: &str,
    home_path_configured: bool,
    shadow_home_configured: bool,
    account_id: Option<&str>,
    explicit_codex_home: bool,
    explicit_codex_sqlite_home: bool,
) -> Vec<(String, String)> {
    let env = without_inherited_codex_import_home(platform, env);
    let account_id = account_id.map(str::trim);
    let source_hint = env_get(platform, &env, "CODEX_SQLITE_HOME")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let inherited_home = env_get(platform, &env, "CODEX_HOME")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_some();
    if home_path_configured
        || shadow_home_configured
        || account_id.is_some_and(|value| !value.is_empty() && value != "default")
        || explicit_codex_home
        || explicit_codex_sqlite_home
        || !inherited_home
        || source_hint.is_none()
    {
        return env;
    }
    let overlay_home = resolve_base_codex_home(platform, &env, home_dir, None);
    if codex_path_basename(platform, &overlay_home) != SYNARA_CODEX_HOME_OVERLAY_DIR {
        return env;
    }
    let source_home = resolve_base_codex_home(platform, &env, home_dir, source_hint.as_deref());
    let Ok(canonical_source_home) =
        recognized_inherited_codex_source_home(platform, &overlay_home, &source_home)
    else {
        return env;
    };
    let mut env = env;
    env_set(platform, &mut env, "CODEX_HOME", canonical_source_home);
    env
}

fn open_prepared_home_file(path: &Path) -> Result<fs::File, ()> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options.open(path).map_err(|_| ())
}

fn read_prepared_home_file_snapshot(
    source: &PreparedHomeSource,
    file_name: &str,
) -> Result<Option<Vec<u8>>, ()> {
    let PreparedHomeSource::Bound {
        canonical_home, ..
    } = source
    else {
        return Ok(None);
    };
    assert_prepared_home_identity(source)?;
    let file_path = canonical_home.join(file_name);
    let initial = match fs::symlink_metadata(&file_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            assert_prepared_home_identity(source)?;
            return Ok(None);
        }
        Err(_) => return Err(()),
    };
    if initial.file_type().is_symlink() || !initial.file_type().is_file() {
        return Err(());
    }
    let initial_identity = path_identity_follow(&file_path).ok_or(())?;
    let mut file = open_prepared_home_file(&file_path)?;
    let before = file.metadata().map_err(|_| ())?;
    let before_identity = handle_file_identity(&file).ok_or(())?;
    if !before.file_type().is_file()
        || before_identity != initial_identity
        || !prepared_metadata_matches(&initial, &before)
    {
        return Err(());
    }
    let mut content = Vec::new();
    file.read_to_end(&mut content).map_err(|_| ())?;
    let after = file.metadata().map_err(|_| ())?;
    let after_identity = handle_file_identity(&file).ok_or(())?;
    if after_identity != before_identity
        || !prepared_metadata_matches(&before, &after)
        || content.len() as u64 != after.len()
    {
        return Err(());
    }
    assert_prepared_home_identity(source)?;
    Ok(Some(content))
}

fn parse_managed_codex_config(config: &str) -> Result<toml::Table, ()> {
    let root = config.parse::<toml::Table>().map_err(|_| ())?;
    if let Some(profile_value) = root.get("profile") {
        let profile = profile_value
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or(())?;
        let profiles = root
            .get("profiles")
            .and_then(toml::Value::as_table)
            .ok_or(())?;
        profiles
            .get(profile)
            .and_then(toml::Value::as_table)
            .ok_or(())?;
    }
    Ok(root)
}

fn read_effective_codex_auth_credentials_store_mode(config: &str) -> Result<String, ()> {
    let root = parse_managed_codex_config(config)?;
    let Some(configured) = root.get("cli_auth_credentials_store") else {
        return Ok("file".to_string());
    };
    let mode = configured.as_str().ok_or(())?;
    if matches!(mode, "file" | "keyring" | "auto" | "ephemeral") {
        Ok(mode.to_string())
    } else {
        Err(())
    }
}

fn assert_managed_codex_home_uses_observable_auth(config: &str) -> Result<(), ()> {
    let mode = read_effective_codex_auth_credentials_store_mode(config)?;
    if mode == "keyring" || mode == "auto" {
        Err(())
    } else {
        Ok(())
    }
}

fn assert_codex_sqlite_home_matches_source(
    platform: &str,
    config: &str,
    source_home: &str,
) -> Result<(), ()> {
    let root = parse_managed_codex_config(config)?;
    let Some(configured) = root.get("sqlite_home") else {
        return Ok(());
    };
    let configured = configured.as_str().ok_or(())?;
    if !path_is_absolute(platform, configured)
        || !paths_reference_same_location(platform, configured, source_home)
    {
        return Err(());
    }
    Ok(())
}

fn prepared_codex_authoritative_auth_home(
    context: &RecoveryBindingContext<'_>,
    env: &[(String, String)],
    home_path: Option<&str>,
    home_path_configured: bool,
    shadow_home: Option<&str>,
    account_id: Option<&str>,
) -> Option<String> {
    let source_home = resolve_base_codex_home(context.platform, env, context.home_dir, home_path);
    let ambient_home = resolve_base_codex_home(context.platform, env, context.home_dir, None);
    let has_dedicated_account_home = home_path_configured
        && !paths_reference_same_location(context.platform, &source_home, &ambient_home);
    let shadow_home_resolved = shadow_home
        .map(|value| resolve_base_codex_home(context.platform, env, context.home_dir, Some(value)));
    let segment = codex_overlay_account_segment(
        account_id.unwrap_or(""),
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
    let overlay_home_selected =
        segment.is_some() && shadow_home_resolved.is_none() && !has_dedicated_account_home;
    let authoritative_auth_home = if let Some(shadow) = &shadow_home_resolved {
        shadow.clone()
    } else if overlay_home_selected {
        overlay_home.clone()
    } else {
        source_home.clone()
    };
    let requires_real_private_home = shadow_home_resolved.is_some() || overlay_home_selected;
    let source_home_also_owns_auth =
        resolved_paths_equal(context.platform, &authoritative_auth_home, &source_home);

    if let Some(shadow) = &shadow_home_resolved {
        validate_codex_private_home_path(context.platform, &source_home, shadow).ok()?;
    }
    if overlay_home_selected {
        validate_codex_private_home_path(context.platform, &source_home, &overlay_home).ok()?;
    }

    let source_home_source = bind_codex_prepared_home_source(Path::new(&source_home), false).ok()?;
    let auth_source = if source_home_also_owns_auth {
        source_home_source.clone()
    } else {
        bind_codex_prepared_home_source(
            Path::new(&authoritative_auth_home),
            requires_real_private_home,
        )
        .ok()?
    };
    if !source_home_also_owns_auth
        && prepared_homes_share_identity(&source_home_source, &auth_source)
    {
        return None;
    }
    assert_prepared_auth_and_source_bindings_current(
        &source_home,
        &source_home_source,
        &authoritative_auth_home,
        &auth_source,
    )
    .ok()?;
    if requires_real_private_home
        && let PreparedHomeSource::Bound { canonical_home, .. } = &auth_source
    {
        assert_codex_private_auth_is_not_symlink(canonical_home).ok()?;
    }
    let source_config_snapshot = read_prepared_home_file_snapshot(&source_home_source, "config.toml")
        .ok()?
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    assert_managed_codex_home_uses_observable_auth(&source_config_snapshot).ok()?;
    assert_codex_sqlite_home_matches_source(
        context.platform,
        &source_config_snapshot,
        &source_home,
    )
    .ok()?;
    assert_prepared_auth_and_source_bindings_current(
        &source_home,
        &source_home_source,
        &authoritative_auth_home,
        &auth_source,
    )
    .ok()?;
    Some(authoritative_auth_home)
}

fn build_codex_context(
    context: &RecoveryBindingContext<'_>,
    instance: &crate::provider_instances::ResolvedInstance,
) -> Option<DriverContext> {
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
    let explicit_codex_home = selected
        .selected_env
        .iter()
        .any(|(key, _)| env_key_equal(context.platform, key, "CODEX_HOME"));
    let explicit_codex_sqlite_home = selected
        .selected_env
        .iter()
        .any(|(key, _)| env_key_equal(context.platform, key, "CODEX_SQLITE_HOME"));
    let mut env = context.base_env.to_vec();
    for (key, value) in &selected.selected_env {
        env_set(context.platform, &mut env, key, value.clone());
    }
    env = resolve_codex_process_source_environment(
        context.platform,
        env,
        context.home_dir,
        home_path_raw.is_some(),
        shadow_raw.is_some(),
        account_id.as_deref(),
        explicit_codex_home,
        explicit_codex_sqlite_home,
    );
    let needs_overlay_home = !instance.is_default
        || account_id
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        || shadow_home.is_some();
    let codex_home = if needs_overlay_home {
        env = without_inherited_codex_import_home(context.platform, env);
        prepared_codex_authoritative_auth_home(
            context,
            &env,
            home_path.as_deref(),
            home_path_raw.is_some(),
            shadow_home.as_deref(),
            account_id.as_deref(),
        )?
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
    Some(DriverContext {
        env,
        home_dir,
        isolate_credentials,
        codex_binary_path,
        claude_binary_path,
        binary,
    })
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
        build_codex_context(context, &instance)?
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

/// Upstream `CodexProcessEnvInput` fields that drive overlay materialization.
#[derive(Clone, Debug)]
pub(crate) struct CodexOverlayRequest<'a> {
    pub platform: &'a str,
    pub env: &'a [(String, String)],
    pub home_dir: &'a str,
    pub home_path: Option<&'a str>,
    pub shadow_home_path: Option<&'a str>,
    pub account_id: Option<&'a str>,
    pub append_config_toml: Option<&'a str>,
    pub codex_import_home: Option<&'a str>,
    pub expected_shared_continuation_generation: Option<&'a str>,
    pub allow_legacy_shared_continuation_migration: bool,
    pub explicit_codex_home: bool,
    pub explicit_codex_sqlite_home: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreparedCodexOverlay {
    pub source_home: String,
    pub overlay_home: Option<String>,
    pub generation: Option<String>,
    pub source_config: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SharedContinuationSourcePolicy {
    CreateIfMissing,
    RequirePrepared,
}

fn resolved_codex_overlay_environment(input: &CodexOverlayRequest<'_>) -> Vec<(String, String)> {
    resolve_codex_process_source_environment(
        input.platform,
        input.env.to_vec(),
        input.home_dir,
        input
            .home_path
            .is_some_and(|value| !value.trim().is_empty()),
        input
            .shadow_home_path
            .is_some_and(|value| !value.trim().is_empty()),
        input.account_id,
        input.explicit_codex_home,
        input.explicit_codex_sqlite_home,
    )
}

fn resolved_native_path(platform: &str, value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(absolute) = std::path::absolute(trimmed) {
        return absolute.to_string_lossy().into_owned();
    }
    let mut path = PathBuf::from(trimmed);
    if !path.is_absolute()
        && let Ok(cwd) = std::env::current_dir()
    {
        path = cwd.join(path);
    }
    let _ = platform;
    path.to_string_lossy().into_owned()
}

fn validate_codex_sqlite_home_for_overlay(
    platform: &str,
    config: &str,
    source_home: &str,
) -> Result<(), String> {
    let root = parse_managed_codex_config(config).map_err(|_| {
        "Codex config.toml must be valid TOML so Synara can verify managed account state safely."
            .to_string()
    })?;
    let Some(configured) = root.get("sqlite_home") else {
        return Ok(());
    };
    let configured_string = configured.as_str();
    let matches = configured_string.is_some_and(|value| {
        path_is_absolute(platform, value)
            && paths_reference_same_location(platform, value, source_home)
    });
    if matches {
        return Ok(());
    }
    let display = configured_string
        .filter(|value| !value.is_empty())
        .unwrap_or("<invalid>");
    Err(format!(
        "Codex config sqlite_home at {display} must resolve to the source CODEX_HOME {} so Synara account overlays share one continuation database.",
        resolved_native_path(platform, source_home)
    ))
}

fn create_private_file_new(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn remove_file_force(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn remove_path_force(path: &Path) -> std::io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() {
        return match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) => {
                #[cfg(windows)]
                {
                    if fs::remove_dir(path).is_ok() {
                        return Ok(());
                    }
                }
                Err(error)
            }
        };
    }
    if metadata.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn metadata_is_private_single_link_regular_file(metadata: &fs::Metadata) -> bool {
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.nlink() == 1 && (metadata.mode() & 0o777) == 0o600
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(windows)]
fn path_has_single_hard_link(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    let mut options = fs::OpenOptions::new();
    options
        .access_mode(0)
        .share_mode(7)
        .custom_flags(0x0200_0000);
    let Ok(file) = options.open(path) else {
        return false;
    };
    let mut info: WinByHandleFileInformation = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        GetFileInformationByHandle(
            file.as_raw_handle() as *mut core::ffi::c_void,
            &mut info,
        )
    };
    ok != 0 && info.number_of_links == 1
}

fn path_is_private_single_link_regular_file(path: &Path, metadata: &fs::Metadata) -> bool {
    if !metadata_is_private_single_link_regular_file(metadata) {
        return false;
    }
    #[cfg(windows)]
    {
        path_has_single_hard_link(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        true
    }
}

/// Upstream `writeCodexOverlayConfigAtomically`: leave an unchanged private
/// regular config in place, otherwise publish a `0o600` temporary file by
/// rename while preserving cleanup failures.
pub(crate) fn write_codex_overlay_config_atomically(
    target_path: &Path,
    contents: &str,
) -> Result<(), String> {
    let stable = (|| -> Option<bool> {
        let before = fs::symlink_metadata(target_path).ok()?;
        if !path_is_private_single_link_regular_file(target_path, &before) {
            return None;
        }
        if fs::read_to_string(target_path).ok()? != contents {
            return None;
        }
        let after = fs::symlink_metadata(target_path).ok()?;
        let identity_before = path_identity_follow(target_path);
        let identity_after = path_identity_follow(target_path);
        (prepared_metadata_matches(&before, &after) && identity_before == identity_after)
            .then_some(true)
    })()
    .unwrap_or(false);
    if stable {
        return Ok(());
    }
    let temporary_path = PathBuf::from(format!(
        "{}.{}.{}.tmp",
        target_path.to_string_lossy(),
        std::process::id(),
        crate::orchestration_engine::uuid_v4()
    ));
    let publish = (|| -> Result<(), String> {
        let mut file = create_private_file_new(&temporary_path)
            .map_err(|error| format!("could not create Codex overlay config: {error}"))?;
        use std::io::Write as _;
        file.write_all(contents.as_bytes())
            .map_err(|error| format!("could not write Codex overlay config: {error}"))?;
        drop(file);
        fs::rename(&temporary_path, target_path)
            .map_err(|error| format!("could not publish Codex overlay config: {error}"))
    })();
    if let Err(publication_error) = publish {
        if let Err(cleanup_error) = remove_file_force(&temporary_path) {
            return Err(format!(
                "Codex overlay config publication and temporary-file cleanup both failed.\n{publication_error}\n{cleanup_error}"
            ));
        }
        return Err(publication_error);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TomlMultilineDelimiter {
    Basic,
    Literal,
}

fn scan_toml_line(line: &str, open: Option<TomlMultilineDelimiter>) -> Option<TomlMultilineDelimiter> {
    let bytes = line.as_bytes();
    let mut state = open;
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if state.is_none() {
            if byte == b'#' {
                return None;
            }
            if bytes[index..].starts_with(b"\"\"\"") {
                state = Some(TomlMultilineDelimiter::Basic);
                index += 3;
            } else if bytes[index..].starts_with(b"'''") {
                state = Some(TomlMultilineDelimiter::Literal);
                index += 3;
            } else if byte == b'"' {
                index += 1;
                while index < bytes.len() && bytes[index] != b'"' {
                    index += if bytes[index] == b'\\' { 2 } else { 1 };
                }
                index += 1;
            } else if byte == b'\'' {
                if let Some(close) = line[index + 1..].find('\'') {
                    index = index + 1 + close + 1;
                } else {
                    return None;
                }
            } else {
                index += 1;
            }
            continue;
        }
        if state == Some(TomlMultilineDelimiter::Basic) && byte == b'\\' {
            index += 2;
            continue;
        }
        let delimiter = match state {
            Some(TomlMultilineDelimiter::Basic) => b'"',
            Some(TomlMultilineDelimiter::Literal) => b'\'',
            None => unreachable!(),
        };
        let mut count = 0usize;
        while index + count < bytes.len() && bytes[index + count] == delimiter {
            count += 1;
        }
        if count >= 3 {
            state = None;
            index += count.min(5);
            continue;
        }
        index += count.max(1);
    }
    state
}

fn split_config_lines(config: &str) -> (Vec<&str>, Vec<bool>) {
    let lines: Vec<&str> = config.split('\n').collect();
    let mut structural = Vec::with_capacity(lines.len());
    let mut open: Option<TomlMultilineDelimiter> = None;
    for line in &lines {
        structural.push(open.is_none());
        open = scan_toml_line(line, open);
    }
    (lines, structural)
}

fn normalize_toml_table_header_line(line: &str) -> Option<Vec<String>> {
    let text = line.trim_end_matches('\r');
    let bytes = text.as_bytes();
    let mut start = 0usize;
    while start < bytes.len() && matches!(bytes[start], b' ' | b'\t') {
        start += 1;
    }
    if start >= bytes.len() || bytes[start] != b'[' {
        return None;
    }
    let mut close = None;
    let mut index = start + 1;
    while index < bytes.len() {
        if bytes[index] == b']' {
            let rest = text[index + 1..].trim_start_matches([' ', '\t']);
            if rest.is_empty() || rest.starts_with('#') {
                close = Some(index);
                break;
            }
        }
        index += 1;
    }
    let close = close?;
    let inner = text[start + 1..close].trim_matches([' ', '\t']);
    if inner.is_empty() {
        return None;
    }
    let chars: Vec<char> = inner.chars().collect();
    let mut cursor = 0usize;
    let skip_whitespace = |cursor: &mut usize| {
        while *cursor < chars.len() && matches!(chars[*cursor], ' ' | '\t') {
            *cursor += 1;
        }
    };
    let parse_basic_quoted = |cursor: &mut usize| -> Option<String> {
        *cursor += 1;
        let mut value = String::new();
        while *cursor < chars.len() {
            let character = chars[*cursor];
            *cursor += 1;
            if character == '"' {
                return Some(value);
            }
            if character != '\\' {
                if (character as u32) < 0x20 {
                    return None;
                }
                value.push(character);
                continue;
            }
            if *cursor >= chars.len() {
                return None;
            }
            let escape = chars[*cursor];
            *cursor += 1;
            match escape {
                'b' => value.push('\u{8}'),
                't' => value.push('\t'),
                'n' => value.push('\n'),
                'f' => value.push('\u{c}'),
                'r' => value.push('\r'),
                '"' => value.push('"'),
                '\\' => value.push('\\'),
                'u' | 'U' => {
                    let length = if escape == 'u' { 4 } else { 8 };
                    if *cursor + length > chars.len() {
                        return None;
                    }
                    let hexadecimal: String =
                        chars[*cursor..*cursor + length].iter().collect();
                    if hexadecimal.len() != length
                        || !hexadecimal.chars().all(|c| c.is_ascii_hexdigit())
                    {
                        return None;
                    }
                    let code_point = u32::from_str_radix(&hexadecimal, 16).ok()?;
                    if code_point > 0x10ffff
                        || (0xd800..=0xdfff).contains(&code_point)
                    {
                        return None;
                    }
                    value.push(char::from_u32(code_point)?);
                    *cursor += length;
                }
                _ => return None,
            }
        }
        None
    };
    let mut parts = Vec::new();
    while cursor < chars.len() {
        skip_whitespace(&mut cursor);
        let part = if cursor < chars.len() && chars[cursor] == '"' {
            parse_basic_quoted(&mut cursor)?
        } else if cursor < chars.len() && chars[cursor] == '\'' {
            cursor += 1;
            let start_part = cursor;
            while cursor < chars.len() && chars[cursor] != '\'' {
                cursor += 1;
            }
            if cursor >= chars.len() {
                return None;
            }
            let value: String = chars[start_part..cursor].iter().collect();
            cursor += 1;
            value
        } else {
            let start_part = cursor;
            while cursor < chars.len()
                && (chars[cursor].is_ascii_alphanumeric()
                    || matches!(chars[cursor], '_' | '-'))
            {
                cursor += 1;
            }
            if cursor == start_part {
                return None;
            }
            chars[start_part..cursor].iter().collect()
        };
        parts.push(part);
        skip_whitespace(&mut cursor);
        if cursor == chars.len() {
            break;
        }
        if chars[cursor] != '.' {
            return None;
        }
        cursor += 1;
        skip_whitespace(&mut cursor);
        if cursor == chars.len() {
            return None;
        }
    }
    (!parts.is_empty()).then_some(parts)
}

fn find_toml_table_header_location(config: &str, header: &str) -> Option<(usize, usize)> {
    let target = normalize_toml_table_header_line(header)?;
    let (lines, structural) = split_config_lines(config);
    let mut offset = 0usize;
    for (index, raw_line) in lines.iter().enumerate() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if structural[index]
            && normalize_toml_table_header_line(line).as_deref() == Some(target.as_slice())
        {
            return Some((offset, offset + line.len()));
        }
        offset += raw_line.len() + 1;
    }
    None
}

fn find_next_toml_table_header_index(config: &str, start: usize) -> usize {
    if start >= config.len() {
        return config.len();
    }
    let tail = &config[start..];
    let (lines, structural) = split_config_lines(tail);
    let mut offset = 0usize;
    for (index, raw_line) in lines.iter().enumerate() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if structural[index] && normalize_toml_table_header_line(line).is_some() {
            return start + offset;
        }
        offset += raw_line.len() + 1;
    }
    config.len()
}

fn config_has_toml_table_header(config: &str, header: &str) -> bool {
    find_toml_table_header_location(config, header).is_some()
}

fn split_toml_tables(snippet: &str) -> Vec<String> {
    let (lines, structural) = split_config_lines(snippet);
    let mut tables = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if structural[index] && line.trim_start().starts_with('[') && !current.is_empty() {
            let table = current.join("\n").trim().to_string();
            if !table.is_empty() {
                tables.push(table);
            }
            current.clear();
        }
        current.push(line);
    }
    if !current.is_empty() {
        let table = current.join("\n").trim().to_string();
        if !table.is_empty() {
            tables.push(table);
        }
    }
    tables
}

fn find_toml_table_header_in_namespace(
    config: &str,
    namespace_header: &str,
) -> Option<(usize, usize)> {
    let namespace = normalize_toml_table_header_line(namespace_header)?;
    let (lines, structural) = split_config_lines(config);
    let mut offset = 0usize;
    for (index, raw_line) in lines.iter().enumerate() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if structural[index]
            && let Some(table) = normalize_toml_table_header_line(line)
            && table.len() >= namespace.len()
            && table[..namespace.len()] == namespace
        {
            return Some((offset, offset + line.len()));
        }
        offset += raw_line.len() + 1;
    }
    None
}

fn remove_toml_table_namespace(config: &str, namespace_header: &str) -> String {
    let mut result = config.to_string();
    loop {
        let Some((start, end)) = find_toml_table_header_in_namespace(&result, namespace_header)
        else {
            return result;
        };
        let table_end = find_next_toml_table_header_index(&result, end);
        let mut next = String::with_capacity(result.len());
        next.push_str(&result[..start]);
        next.push_str(&result[table_end..]);
        result = next;
    }
}

fn find_toml_key_assignment_value_index(line: &str, key: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut cursor = 0usize;
    while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
        cursor += 1;
    }
    if cursor >= bytes.len() {
        return None;
    }
    let parsed_key = if bytes[cursor] == b'"' {
        let start = cursor;
        cursor += 1;
        while cursor < bytes.len() {
            if bytes[cursor] == b'\\' {
                cursor += 2;
                continue;
            }
            if bytes[cursor] == b'"' {
                cursor += 1;
                break;
            }
            cursor += 1;
        }
        let token = &line[start..cursor.min(line.len())];
        normalize_toml_table_header_line(&format!("[{token}]"))?
    } else if bytes[cursor] == b'\'' {
        let start = cursor;
        cursor += 1;
        while cursor < bytes.len() && bytes[cursor] != b'\'' {
            cursor += 1;
        }
        if cursor >= bytes.len() {
            return None;
        }
        cursor += 1;
        let token = &line[start..cursor];
        normalize_toml_table_header_line(&format!("[{token}]"))?
    } else {
        let start = cursor;
        while cursor < bytes.len()
            && (bytes[cursor].is_ascii_alphanumeric()
                || matches!(bytes[cursor], b'_' | b'-'))
        {
            cursor += 1;
        }
        if cursor == start {
            return None;
        }
        vec![line[start..cursor].to_string()]
    };
    if parsed_key.len() != 1 || parsed_key[0] != key {
        return None;
    }
    while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
        cursor += 1;
    }
    if cursor >= bytes.len() || bytes[cursor] != b'=' {
        return None;
    }
    cursor += 1;
    while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
        cursor += 1;
    }
    Some(cursor)
}

fn merge_toml_string_array_values(
    config: &str,
    table_header: &str,
    key: &str,
    values: &[String],
) -> String {
    let mut additions: Vec<String> = Vec::new();
    for value in values {
        if !value.is_empty() && !additions.contains(value) {
            additions.push(value.clone());
        }
    }
    if additions.is_empty() {
        return config.to_string();
    }
    let Some((_, header_end)) = find_toml_table_header_location(config, table_header) else {
        return config.to_string();
    };
    let table_start = header_end;
    let table_end = find_next_toml_table_header_index(config, table_start);
    let table_body = &config[table_start..table_end];
    let (body_lines, body_structural) = split_config_lines(table_body);
    let mut open_bracket_index = None;
    let mut offset = 0usize;
    for (index, line) in body_lines.iter().enumerate() {
        let value_index = if body_structural[index] {
            find_toml_key_assignment_value_index(line, key)
        } else {
            None
        };
        if let Some(value_index) = value_index
            && line[value_index..].starts_with('[')
        {
            open_bracket_index = Some(offset + value_index);
            break;
        }
        offset += line.len() + 1;
    }
    if let Some(open_bracket_index) = open_bracket_index {
        let existing_values = match table_body.parse::<toml::Table>() {
            Ok(table) => match table.get(key) {
                Some(toml::Value::Array(items)) => {
                    let strings = items.iter().filter_map(toml::Value::as_str);
                    Some(strings.map(str::to_string).collect::<Vec<_>>())
                }
                _ => None,
            },
            Err(_) => None,
        };
        let Some(existing_values) = existing_values else {
            return config.to_string();
        };
        let missing: Vec<&String> = additions
            .iter()
            .filter(|value| !existing_values.contains(value))
            .collect();
        if missing.is_empty() {
            return config.to_string();
        }
        let insert_at = table_start + open_bracket_index + 1;
        let separator = if existing_values.is_empty() { "" } else { ", " };
        let inserted = missing
            .into_iter()
            .map(|value| {
                serde_json::to_string(value).unwrap_or_default()
            })
            .collect::<Vec<_>>()
            .join(", ");
        let mut result = String::with_capacity(config.len() + inserted.len() + separator.len());
        result.push_str(&config[..insert_at]);
        result.push_str(&inserted);
        result.push_str(separator);
        result.push_str(&config[insert_at..]);
        return result;
    }
    let encoded = additions.iter().map(|value| {
        serde_json::to_string(&value).unwrap_or_else(|_| format!("\"{value}\""))
    });
    let list = encoded.collect::<Vec<_>>().join(", ");
    let mut result = String::with_capacity(config.len() + key.len() + list.len() + 8);
    result.push_str(&config[..table_start]);
    result.push('\n');
    result.push_str(key);
    result.push_str(" = [");
    result.push_str(&list);
    result.push(']');
    result.push_str(&config[table_start..]);
    result
}

fn merge_shell_env_policy_exclude(config: &str, env_var_name: &str) -> String {
    merge_toml_string_array_values(
        config,
        "[shell_environment_policy]",
        "exclude",
        &[env_var_name.to_string()],
    )
}

fn is_safe_plugin_section_header(value: &str) -> bool {
    if value.len() > MAX_CONFIG_SUPPRESSION_HEADER_LENGTH {
        return false;
    }
    let Some(inner) = value
        .strip_prefix("[plugins.\"")
        .and_then(|rest| rest.strip_suffix("\"]"))
    else {
        return false;
    };
    !inner.is_empty()
        && !inner.contains('"')
        && !inner.contains('\r')
        && !inner.contains('\n')
}

fn normalize_plugin_header_key(header: &str) -> Option<Vec<String>> {
    normalize_toml_table_header_line(header)
}

fn disable_codex_config_sections(
    config: &str,
    section_headers: &[String],
    append_missing: bool,
) -> Result<String, String> {
    let mut targets: Vec<(Vec<String>, String)> = Vec::new();
    for header in section_headers {
        if !is_safe_plugin_section_header(header) {
            continue;
        }
        if let Some(table_name) = normalize_plugin_header_key(header)
            && !targets
                .iter()
                .any(|(existing, _)| existing == &table_name)
        {
            targets.push((table_name, header.clone()));
        }
    }
    let lines: Vec<&str> = config
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let (_, structural) = split_config_lines(config);
    let mut output: Vec<String> = Vec::new();
    let mut in_target_section = false;
    let mut seen_target_sections: Vec<Vec<String>> = Vec::new();
    let mut target_section_has_enabled = false;
    let close_target_section = |output: &mut Vec<String>, has_enabled: bool, in_target: bool| {
        if in_target && !has_enabled {
            output.push("enabled = false".to_string());
        }
    };
    for (index, line) in lines.iter().enumerate() {
        if !structural.get(index).copied().unwrap_or(false) {
            output.push((*line).to_string());
            continue;
        }
        if let Some(table_name) = normalize_toml_table_header_line(line) {
            close_target_section(&mut output, target_section_has_enabled, in_target_section);
            in_target_section = targets
                .iter()
                .any(|(target, _)| target == &table_name);
            if in_target_section && !seen_target_sections.contains(&table_name) {
                seen_target_sections.push(table_name);
            }
            target_section_has_enabled = false;
            output.push((*line).to_string());
            continue;
        }
        if in_target_section
            && let Some(value_index) = find_toml_key_assignment_value_index(line, "enabled")
        {
            let remainder = &line[value_index..];
            let valid = if let Some(rest) = remainder
                .strip_prefix("true")
                .or_else(|| remainder.strip_prefix("false"))
            {
                let rest = rest.trim_start_matches([' ', '\t']);
                rest.is_empty() || rest.starts_with('#')
            } else {
                false
            };
            if !valid {
                return Err(
                    "Codex plugin enabled must be a boolean before Synara can disable it."
                        .to_string(),
                );
            }
            output.push("enabled = false".to_string());
            target_section_has_enabled = true;
            continue;
        }
        output.push((*line).to_string());
    }
    close_target_section(&mut output, target_section_has_enabled, in_target_section);
    if append_missing {
        for (table_name, header) in &targets {
            if seen_target_sections.contains(table_name) {
                continue;
            }
            if output.last().is_some_and(|line| !line.trim().is_empty()) {
                output.push(String::new());
            }
            output.push(header.clone());
            output.push("enabled = false".to_string());
        }
    }
    Ok(output.join("\n"))
}

fn find_conflicting_local_browser_plugin_sections(config: &str) -> Vec<String> {
    let (lines, structural) = split_config_lines(config);
    let mut found = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if !structural[index] {
            continue;
        }
        let trimmed = line.strip_suffix('\r').unwrap_or(line).trim();
        let Some(inner) = trimmed
            .strip_prefix("[plugins.\"")
            .and_then(|rest| rest.strip_suffix("\"]"))
        else {
            continue;
        };
        let Some(prefix) = inner.strip_suffix("-browser@local") else {
            continue;
        };
        if prefix.len() >= 6
            && prefix.as_bytes()[0].is_ascii_lowercase()
            && prefix
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            && !found.contains(&trimmed.to_string())
        {
            found.push(trimmed.to_string());
        }
    }
    found
}

fn read_synara_config_suppressions(marker_path: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(marker_path) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(object) = value.as_object() else {
        return Vec::new();
    };
    if object.get("version").and_then(Value::as_u64) != Some(1) {
        return Vec::new();
    }
    let Some(items) = object.get("sectionHeaders").and_then(Value::as_array) else {
        return Vec::new();
    };
    if items.len() > MAX_CONFIG_SUPPRESSION_SECTIONS {
        return Vec::new();
    }
    let mut headers = Vec::new();
    for item in items {
        let Some(header) = item.as_str().filter(|header| is_safe_plugin_section_header(header))
        else {
            continue;
        };
        if !headers.contains(&header.to_string()) {
            headers.push(header.to_string());
        }
    }
    headers
}

fn write_synara_config_suppressions(
    marker_path: &Path,
    section_headers: &[String],
) -> Result<(), String> {
    let mut normalized: Vec<String> = Vec::new();
    for header in section_headers {
        if !is_safe_plugin_section_header(header) {
            continue;
        }
        if !normalized.contains(header) {
            normalized.push(header.clone());
        }
    }
    normalized.truncate(MAX_CONFIG_SUPPRESSION_SECTIONS);
    let mut content = String::from("{\n  \"version\": 1,\n  \"sectionHeaders\": ");
    if normalized.is_empty() {
        content.push_str("[]\n}\n");
    } else {
        content.push_str("[\n");
        for (index, header) in normalized.iter().enumerate() {
            content.push_str("    ");
            content.push_str(
                &serde_json::to_string(header)
                    .map_err(|error| format!("could not encode config suppressions: {error}"))?,
            );
            if index + 1 < normalized.len() {
                content.push(',');
            }
            content.push('\n');
        }
        content.push_str("  ]\n}\n");
    }
    let temporary_path = PathBuf::from(format!(
        "{}.{}.tmp",
        marker_path.to_string_lossy(),
        std::process::id()
    ));
    let result = (|| -> Result<(), String> {
        let mut file = create_private_file_new(&temporary_path)
            .map_err(|error| format!("could not create config suppression marker: {error}"))?;
        use std::io::Write as _;
        file.write_all(content.as_bytes())
            .map_err(|error| format!("could not write config suppression marker: {error}"))?;
        drop(file);
        fs::rename(&temporary_path, marker_path)
            .map_err(|error| format!("could not publish config suppression marker: {error}"))
    })();
    if let Err(error) = result {
        let _ = remove_file_force(&temporary_path);
        return Err(error);
    }
    Ok(())
}

fn find_managed_config_block(
    lines: &[&str],
    structural: &[bool],
    from: usize,
) -> Option<(usize, usize)> {
    let mut begin = None;
    for (index, raw_line) in lines.iter().enumerate().skip(from) {
        if !structural.get(index).copied().unwrap_or(false) {
            continue;
        }
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line == SYNARA_MANAGED_CODEX_CONFIG_BEGIN {
            begin = Some(index);
        } else if line == SYNARA_MANAGED_CODEX_CONFIG_END
            && let Some(begin) = begin
        {
            return Some((begin, index));
        }
    }
    None
}

fn append_config_block(config: &str, block: &str) -> String {
    let base = config.trim_end();
    if base.is_empty() {
        format!("{block}\n")
    } else {
        format!("{base}\n\n{block}\n")
    }
}

fn extract_managed_codex_config_section(config: &str) -> Option<String> {
    let (lines, structural) = split_config_lines(config);
    let (begin, end) = find_managed_config_block(&lines, &structural, 0)?;
    let content = lines[begin + 1..end].join("\n");
    let trimmed = content.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn remove_managed_codex_config_sections(config: &str) -> String {
    let (lines, structural) = split_config_lines(config);
    let mut kept: Vec<&str> = Vec::new();
    let mut index = 0usize;
    while index < lines.len() {
        let Some((begin, end)) = find_managed_config_block(&lines, &structural, index) else {
            kept.extend_from_slice(&lines[index..]);
            break;
        };
        kept.extend_from_slice(&lines[index..begin]);
        index = end + 1;
    }
    kept.join("\n")
}

fn append_managed_codex_config_section(config: &str, section: &str) -> String {
    let mut overlay_config = config.to_string();
    let Some(managed_mcp_name) =
        normalize_toml_table_header_line(SYNARA_MANAGED_CODEX_MCP_TABLE_HEADER)
    else {
        return overlay_config;
    };
    let mut tables: Vec<String> = Vec::new();
    for table in split_toml_tables(section.trim()) {
        let header = table.lines().next().map(str::trim).unwrap_or("");
        if header.is_empty() {
            tables.push(table);
            continue;
        }
        let Some(table_name) = normalize_toml_table_header_line(header) else {
            tables.push(table);
            continue;
        };
        if table_name.len() > managed_mcp_name.len()
            && table_name[..managed_mcp_name.len()] == managed_mcp_name
        {
            continue;
        }
        if table_name == managed_mcp_name {
            overlay_config =
                remove_toml_table_namespace(&overlay_config, SYNARA_MANAGED_CODEX_MCP_TABLE_HEADER);
            let mut lines = vec![header.to_string()];
            for line in table.lines().skip(1) {
                if let Some(value_index) = find_toml_key_assignment_value_index(line, "url")
                    .or_else(|| find_toml_key_assignment_value_index(line, "bearer_token_env_var"))
                    && value_index <= line.len()
                {
                    lines.push(line.to_string());
                }
            }
            tables.push(lines.join("\n"));
            continue;
        }
        if !config_has_toml_table_header(&overlay_config, header) {
            tables.push(table);
        }
    }
    if tables.is_empty() {
        return overlay_config;
    }
    append_config_block(
        &overlay_config,
        &format!(
            "{}\n{}\n{}",
            SYNARA_MANAGED_CODEX_CONFIG_BEGIN,
            tables.join("\n\n"),
            SYNARA_MANAGED_CODEX_CONFIG_END
        ),
    )
}

fn write_managed_codex_overlay_config(
    overlay_home: &Path,
    source_config: &str,
    append_config_toml: Option<&str>,
) -> Result<(), String> {
    let suppression_marker_path = overlay_home.join(SYNARA_CONFIG_SUPPRESSIONS_FILE);
    let mut suppressed_sections: Vec<String> = SYNARA_COMPETING_BROWSER_PLUGIN_SECTION_HEADERS
        .iter()
        .map(|header| header.to_string())
        .collect();
    for header in find_conflicting_local_browser_plugin_sections(source_config) {
        if !suppressed_sections.contains(&header) {
            suppressed_sections.push(header);
        }
    }
    for header in read_synara_config_suppressions(&suppression_marker_path) {
        if !suppressed_sections.contains(&header) {
            suppressed_sections.push(header);
        }
    }
    suppressed_sections.truncate(MAX_CONFIG_SUPPRESSION_SECTIONS);
    let overlay_config_path = overlay_home.join("config.toml");
    let disabled = disable_codex_config_sections(source_config, &suppressed_sections, true)?;
    let mut overlay_config = remove_managed_codex_config_sections(&disabled);
    let managed_section = match append_config_toml {
        Some(section) => Some(section.to_string()),
        None => match fs::read_to_string(&overlay_config_path) {
            Ok(content) => extract_managed_codex_config_section(&content),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(format!(
                    "could not read Codex overlay config at {}: {error}",
                    overlay_config_path.display()
                ));
            }
        },
    };
    if let Some(managed_section) = managed_section
        && !managed_section.trim().is_empty()
    {
        overlay_config = append_managed_codex_config_section(&overlay_config, &managed_section);
        if let Ok(pattern) = regex::Regex::new(r#"bearer_token_env_var\s*=\s*"([^"]+)""#)
            && let Some(captures) = pattern.captures(&managed_section)
            && let Some(token_env_var) = captures.get(1)
        {
            overlay_config = merge_shell_env_policy_exclude(&overlay_config, token_env_var.as_str());
        }
    }
    write_codex_overlay_config_atomically(&overlay_config_path, &overlay_config)?;
    write_synara_config_suppressions(&suppression_marker_path, &suppressed_sections)
}

fn create_overlay_symlink(source: &Path, target: &Path, is_directory: bool) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let _ = is_directory;
        std::os::unix::fs::symlink(source, target)
    }
    #[cfg(windows)]
    {
        if is_directory {
            std::os::windows::fs::symlink_dir(source, target)
        } else {
            std::os::windows::fs::symlink_file(source, target)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (source, target, is_directory);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "symlinks unavailable",
        ))
    }
}

fn link_or_copy_codex_overlay_entry(
    entry_name: &str,
    source_path: &Path,
    target_path: &Path,
    is_directory: bool,
) -> Result<(), String> {
    match create_overlay_symlink(source_path, target_path, is_directory) {
        Ok(()) => Ok(()),
        Err(error) => {
            if !is_directory && CODEX_OVERLAY_SHARED_STATE_FILES.contains(&entry_name) {
                fs::copy(source_path, target_path)
                    .map(|_| ())
                    .map_err(|copy_error| {
                        format!(
                            "could not link or copy Codex overlay entry {entry_name}: {error}; copy failed: {copy_error}"
                        )
                    })
            } else {
                Err(format!(
                    "could not link Codex overlay entry {entry_name}: {error}"
                ))
            }
        }
    }
}

fn ensure_codex_overlay_symlink(
    entry_name: &str,
    source_path: &Path,
    target_path: &Path,
    is_directory: bool,
    force: bool,
) -> Result<(), String> {
    let existing = match fs::symlink_metadata(target_path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => None,
    };
    if let Some(metadata) = existing {
        if metadata.file_type().is_symlink()
            && fs::read_link(target_path)
                .map(|target| target.to_string_lossy() == source_path.to_string_lossy())
                .unwrap_or(false)
        {
            return Ok(());
        }
        if force
            || metadata.file_type().is_symlink()
            || CODEX_OVERLAY_SHARED_STATE_FILES.contains(&entry_name)
        {
            remove_path_force(target_path).map_err(|error| {
                format!(
                    "could not replace Codex overlay entry at {}: {error}",
                    target_path.display()
                )
            })?;
        } else {
            return Ok(());
        }
    }
    link_or_copy_codex_overlay_entry(entry_name, source_path, target_path, is_directory)
}

fn prioritize_codex_overlay_entries(entries: Vec<String>) -> Vec<String> {
    let mut shared = Vec::new();
    let mut other = Vec::new();
    for entry in entries {
        if CODEX_OVERLAY_SHARED_STATE_FILES.contains(&entry.as_str()) {
            shared.push(entry);
        } else {
            other.push(entry);
        }
    }
    shared.extend(other);
    shared
}

fn is_codex_sqlite_state_entry(entry_name: &str) -> bool {
    let base = entry_name
        .strip_suffix("-wal")
        .or_else(|| entry_name.strip_suffix("-shm"))
        .or_else(|| entry_name.strip_suffix("-journal"))
        .unwrap_or(entry_name);
    base.len() > ".sqlite".len() && base.ends_with(".sqlite")
}

fn is_shared_continuation_entry(entry_name: &str) -> bool {
    CODEX_SHARED_CONTINUATION_DIRECTORIES.contains(&entry_name)
        || CODEX_SHARED_CONTINUATION_FILES.contains(&entry_name)
}

fn is_shared_continuation_lock_entry(entry_name: &str) -> bool {
    entry_name == SYNARA_SHARED_CONTINUATION_LOCK_DIRECTORY
        || entry_name.starts_with(&format!(
            "{SYNARA_SHARED_CONTINUATION_LOCK_DIRECTORY}{SYNARA_SHARED_CONTINUATION_LOCK_QUARANTINE_INFIX}"
        ))
}

fn remove_legacy_codex_overlay_sqlite_links(overlay_home: &str) -> Result<(), String> {
    let entries = fs::read_dir(overlay_home)
        .map_err(|error| format!("could not read Codex overlay at {overlay_home}: {error}"))?;
    for entry in entries {
        let entry = entry
            .map_err(|error| format!("could not read Codex overlay entry: {error}"))?;
        let entry_name = entry.file_name().to_string_lossy().into_owned();
        if !is_codex_sqlite_state_entry(&entry_name) {
            continue;
        }
        let target_path = entry.path();
        let metadata = fs::symlink_metadata(&target_path).map_err(|error| {
            format!(
                "could not inspect legacy Codex overlay database link {}: {error}",
                target_path.display()
            )
        })?;
        if metadata.file_type().is_symlink() {
            remove_file_force(&target_path).map_err(|error| {
                format!(
                    "could not remove legacy Codex overlay database link {}: {error}",
                    target_path.display()
                )
            })?;
        }
    }
    Ok(())
}

fn shared_continuation_entry_kind(entry_name: &str) -> bool {
    shared_continuation_entry_is_directory(entry_name)
}

fn assert_shared_continuation_entry_type(
    entry_name: &str,
    entry_path: &Path,
    is_directory: bool,
    metadata: &fs::Metadata,
) -> Result<(), String> {
    let matches = if is_directory {
        metadata.file_type().is_dir()
    } else {
        metadata.file_type().is_file()
    };
    if matches {
        return Ok(());
    }
    Err(format!(
        "Codex continuation state '{entry_name}' at {} is not a {}.",
        entry_path.display(),
        if is_directory { "directory" } else { "regular file" }
    ))
}

enum SharedContinuationMigrationAction {
    CreateSource,
    LinkOnly,
}

struct SharedContinuationMigration {
    entry_name: String,
    is_directory: bool,
    source_path: PathBuf,
    target_path: PathBuf,
    action: SharedContinuationMigrationAction,
}

fn lstat_optional_overlay(path: &Path) -> Result<Option<fs::Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "Codex continuation state at {} could not be inspected safely: {error}",
            path.display()
        )),
    }
}

fn plan_shared_continuation_migration(
    platform: &str,
    entry_name: &str,
    source_home: &str,
    overlay_home: &str,
) -> Result<Option<SharedContinuationMigration>, String> {
    let is_directory = shared_continuation_entry_kind(entry_name);
    let source_path = Path::new(source_home).join(entry_name);
    let target_path = Path::new(overlay_home).join(entry_name);
    let source_stat = lstat_optional_overlay(&source_path)?;
    let target_stat = lstat_optional_overlay(&target_path)?;
    if target_stat
        .as_ref()
        .is_some_and(|metadata| metadata.file_type().is_symlink())
    {
        let target = resolved_symlink_target(platform, &target_path).map_err(|_| {
            format!(
                "Codex continuation state at {} points outside the shared source home; remove or repair the stale link before starting this account.",
                target_path.display()
            )
        })?;
        if !paths_reference_same_location(
            platform,
            &target,
            &source_path.to_string_lossy(),
        ) {
            return Err(format!(
                "Codex continuation state at {} points outside the shared source home; remove or repair the stale link before starting this account.",
                target_path.display()
            ));
        }
        if let Some(source_stat) = source_stat {
            assert_shared_continuation_entry_type(
                entry_name,
                &source_path,
                is_directory,
                &source_stat,
            )?;
            return Ok(None);
        }
        return Ok(Some(SharedContinuationMigration {
            entry_name: entry_name.to_string(),
            is_directory,
            source_path,
            target_path,
            action: SharedContinuationMigrationAction::CreateSource,
        }));
    }
    match (source_stat, target_stat) {
        (None, None) => Ok(Some(SharedContinuationMigration {
            entry_name: entry_name.to_string(),
            is_directory,
            source_path,
            target_path,
            action: SharedContinuationMigrationAction::CreateSource,
        })),
        (Some(_), None) => Ok(Some(SharedContinuationMigration {
            entry_name: entry_name.to_string(),
            is_directory,
            source_path,
            target_path,
            action: SharedContinuationMigrationAction::LinkOnly,
        })),
        (None, Some(target_stat)) => {
            assert_shared_continuation_entry_type(
                entry_name,
                &target_path,
                is_directory,
                &target_stat,
            )?;
            Err(format!(
                "Codex continuation state '{entry_name}' exists only in {overlay_home}; refusing to migrate legacy state automatically because an active Codex process may still own it. Move it to {source_home} while Codex is stopped, then retry."
            ))
        }
        (Some(source_stat), Some(target_stat)) => {
            assert_shared_continuation_entry_type(
                entry_name,
                &source_path,
                is_directory,
                &source_stat,
            )?;
            assert_shared_continuation_entry_type(
                entry_name,
                &target_path,
                is_directory,
                &target_stat,
            )?;
            Err(format!(
                "Codex continuation state '{entry_name}' exists as real entries in both {source_home} and {overlay_home}; refusing to replace either copy because an active Codex process may still own it."
            ))
        }
    }
}

fn assert_migration_preconditions_still_hold(
    platform: &str,
    migration: &SharedContinuationMigration,
) -> Result<(), String> {
    let source_stat = lstat_optional_overlay(&migration.source_path)?;
    let target_stat = lstat_optional_overlay(&migration.target_path)?;
    match migration.action {
        SharedContinuationMigrationAction::CreateSource => {
            if source_stat.is_some() {
                return Err(format!(
                    "Codex continuation source appeared during preparation at {}; refusing to overwrite unexpected state.",
                    migration.source_path.display()
                ));
            }
            if let Some(target_stat) = target_stat {
                if target_stat.file_type().is_symlink() {
                    let target =
                        resolved_symlink_target(platform, &migration.target_path).map_err(|_| {
                            format!(
                                "Codex continuation link changed during preparation at {}.",
                                migration.target_path.display()
                            )
                        })?;
                    if !paths_reference_same_location(
                        platform,
                        &target,
                        &migration.source_path.to_string_lossy(),
                    ) {
                        return Err(format!(
                            "Codex continuation link changed during preparation at {}.",
                            migration.target_path.display()
                        ));
                    }
                } else {
                    return Err(format!(
                        "Codex continuation target appeared during preparation at {}; refusing to overwrite unexpected state.",
                        migration.target_path.display()
                    ));
                }
            }
            Ok(())
        }
        SharedContinuationMigrationAction::LinkOnly => {
            let Some(source_stat) = source_stat else {
                return Err(format!(
                    "Codex continuation state changed during preparation for {}; retry after the active writer stops.",
                    migration.entry_name
                ));
            };
            if target_stat.is_some() {
                return Err(format!(
                    "Codex continuation state changed during preparation for {}; retry after the active writer stops.",
                    migration.entry_name
                ));
            }
            assert_shared_continuation_entry_type(
                &migration.entry_name,
                &migration.source_path,
                migration.is_directory,
                &source_stat,
            )
        }
    }
}

fn execute_shared_continuation_migration(
    platform: &str,
    migration: &SharedContinuationMigration,
) -> Result<(), String> {
    assert_migration_preconditions_still_hold(platform, migration)?;
    if matches!(
        migration.action,
        SharedContinuationMigrationAction::CreateSource
    ) {
        if migration.is_directory {
            fs::create_dir(&migration.source_path).map_err(|error| {
                format!(
                    "could not create Codex continuation source at {}: {error}",
                    migration.source_path.display()
                )
            })?;
        } else {
            let file = create_private_file_new(&migration.source_path).map_err(|error| {
                format!(
                    "could not create Codex continuation source at {}: {error}",
                    migration.source_path.display()
                )
            })?;
            drop(file);
        }
    }
    if is_codex_sqlite_state_entry(&migration.entry_name) {
        return Ok(());
    }
    let target_stat = lstat_optional_overlay(&migration.target_path)?;
    if target_stat.as_ref().is_some_and(|metadata| {
        metadata.file_type().is_symlink()
            && fs::read_link(&migration.target_path)
                .ok()
                .map(|target| {
                    let target_text = target.to_string_lossy().into_owned();
                    let resolved = if path_is_absolute(platform, &target_text) {
                        target_text
                    } else {
                        migration
                            .target_path
                            .parent()
                            .unwrap_or_else(|| Path::new("."))
                            .join(target)
                            .to_string_lossy()
                            .into_owned()
                    };
                    paths_reference_same_location(
                        platform,
                        &resolved,
                        &migration.source_path.to_string_lossy(),
                    )
                })
                .unwrap_or(false)
    }) {
        return Ok(());
    }
    link_or_copy_codex_overlay_entry(
        &migration.entry_name,
        &migration.source_path,
        &migration.target_path,
        migration.is_directory,
    )
}

fn assert_required_shared_continuation_entries_prepared_with_error(
    source_home: &str,
) -> Result<(), String> {
    for entry_name in CODEX_SHARED_CONTINUATION_DIRECTORIES
        .iter()
        .copied()
        .chain(CODEX_SHARED_CONTINUATION_FILES.iter().copied())
    {
        let entry_path = Path::new(source_home).join(entry_name);
        let Some(stat) = lstat_optional_overlay(&entry_path)? else {
            return Err(format!(
                "Codex shared continuation source at {source_home} is missing '{entry_name}'; refusing to recreate persisted session state."
            ));
        };
        assert_shared_continuation_entry_type(
            entry_name,
            &entry_path,
            shared_continuation_entry_kind(entry_name),
            &stat,
        )?;
    }
    Ok(())
}

fn read_overlay_generation_state(
    platform: &str,
    source_home: &str,
) -> Result<SharedContinuationGenerationState, String> {
    read_shared_continuation_generation_state(platform, source_home).map_err(|_| {
        format!(
            "Codex shared continuation marker at {} is malformed or belongs to another source home.",
            Path::new(source_home)
                .join(CODEX_SHARED_CONTINUATION_MARKER_FILE)
                .display()
        )
    })
}

fn shared_continuation_marker_document(
    platform: &str,
    source_home: &str,
    metadata: &SharedContinuationGenerationMetadata,
) -> String {
    let identity = resolve_codex_path_identity(platform, source_home);
    let identity_json = serde_json::to_string(&identity).unwrap_or_else(|_| "\"\"".to_string());
    let generation_json = serde_json::to_string(&metadata.generation)
        .unwrap_or_else(|_| "\"\"".to_string());
    let mut content = format!(
        "{{\"version\":{},\"sourceHomeIdentity\":{},\"generation\":{}",
        CODEX_SHARED_CONTINUATION_MARKER_VERSION, identity_json, generation_json
    );
    if metadata.migrated_from_version == Some(1) {
        content.push_str(",\"migratedFromVersion\":1");
    }
    content.push_str("}\n");
    content
}

fn write_shared_continuation_v2_marker(
    platform: &str,
    source_home: &str,
    metadata: &SharedContinuationGenerationMetadata,
) -> Result<bool, String> {
    let marker_path = Path::new(source_home).join(CODEX_SHARED_CONTINUATION_MARKER_FILE);
    let temporary_path = Path::new(source_home).join(format!(
        ".synara-shared-continuation-v2.{}.{}.tmp",
        std::process::id(),
        crate::orchestration_engine::uuid_v4()
    ));
    let content = shared_continuation_marker_document(platform, source_home, metadata);
    let result = (|| -> Result<bool, String> {
        let mut file = create_private_file_new(&temporary_path)
            .map_err(|error| format!("could not create continuation marker: {error}"))?;
        use std::io::Write as _;
        file.write_all(content.as_bytes())
            .map_err(|error| format!("could not write continuation marker: {error}"))?;
        drop(file);
        match fs::hard_link(&temporary_path, &marker_path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(format!("could not publish continuation marker: {error}")),
        }
    })();
    let cleanup = remove_file_force(&temporary_path);
    match result {
        Err(error) => {
            let cleanup_note = cleanup
                .err()
                .map(|cleanup_error| format!("; cleanup failed: {cleanup_error}"))
                .unwrap_or_default();
            Err(format!(
                "Codex shared continuation marker publication or cleanup failed: {error}{cleanup_note}"
            ))
        }
        Ok(published) => match cleanup {
            Ok(()) => Ok(published),
            Err(cleanup_error) => Err(format!(
                "Codex shared continuation marker publication or cleanup failed: {cleanup_error}"
            )),
        },
    }
}

fn ensure_shared_continuation_generation_metadata(
    platform: &str,
    source_home: &str,
) -> Result<SharedContinuationGenerationMetadata, String> {
    let existing = read_overlay_generation_state(platform, source_home)?;
    if let SharedContinuationGenerationState::V2(metadata) = existing {
        return Ok(metadata);
    }
    if matches!(existing, SharedContinuationGenerationState::Legacy) {
        assert_required_shared_continuation_entries_prepared_with_error(source_home)?;
    }
    let candidate = SharedContinuationGenerationMetadata {
        generation: crate::orchestration_engine::uuid_v4().to_ascii_lowercase(),
        migrated_from_version: matches!(existing, SharedContinuationGenerationState::Legacy)
            .then_some(1),
    };
    if !write_shared_continuation_v2_marker(platform, source_home, &candidate)? {
        let raced = read_overlay_generation_state(platform, source_home)?;
        let SharedContinuationGenerationState::V2(raced) = raced else {
            return Err(format!(
                "Codex shared continuation generation at {source_home} did not converge after a concurrent writer."
            ));
        };
        if matches!(existing, SharedContinuationGenerationState::Legacy)
            && raced.migrated_from_version != Some(1)
        {
            return Err(format!(
                "Codex shared continuation generation at {source_home} raced with a non-migration marker."
            ));
        }
        return Ok(raced);
    }
    let committed = read_overlay_generation_state(platform, source_home)?;
    let SharedContinuationGenerationState::V2(committed) = committed else {
        return Err(format!(
            "Codex shared continuation generation at {source_home} was not committed safely."
        ));
    };
    if committed.migrated_from_version == Some(1) {
        remove_file_force(
            &Path::new(source_home).join(CODEX_LEGACY_SHARED_CONTINUATION_MARKER_FILE),
        )
        .map_err(|error| format!("could not remove legacy continuation marker: {error}"))?;
    }
    Ok(committed)
}

fn require_shared_continuation_generation_metadata(
    platform: &str,
    source_home: &str,
    expected_generation: Option<&str>,
    allow_legacy_migration: bool,
) -> Result<SharedContinuationGenerationMetadata, String> {
    let expected_generation = expected_generation.map(|value| value.to_ascii_lowercase());
    if expected_generation
        .as_deref()
        .is_some_and(|value| !shared_continuation_generation_is_valid(value))
    {
        return Err("Invalid expected Codex shared continuation generation.".to_string());
    }
    let mut state = read_overlay_generation_state(platform, source_home)?;
    if matches!(state, SharedContinuationGenerationState::Legacy) {
        if !allow_legacy_migration {
            return Err(format!(
                "Codex shared continuation source at {source_home} still uses a legacy marker and cannot satisfy a generation-pinned launch."
            ));
        }
        assert_required_shared_continuation_entries_prepared_with_error(source_home)?;
        state = SharedContinuationGenerationState::V2(
            ensure_shared_continuation_generation_metadata(platform, source_home)?,
        );
    }
    let SharedContinuationGenerationState::V2(metadata) = state else {
        return Err(format!(
            "Codex shared continuation source at {source_home} is missing or damaged; refusing to recreate persisted session state. Restore the original source home before resuming this thread."
        ));
    };
    if let Some(expected) = expected_generation.as_deref()
        && metadata.generation != expected
    {
        return Err(format!(
            "Codex shared continuation source at {source_home} has generation '{}', expected '{expected}'; refusing to launch a persisted cursor against replacement state.",
            metadata.generation
        ));
    }
    if allow_legacy_migration
        && expected_generation.is_none()
        && metadata.migrated_from_version != Some(1)
    {
        return Err(format!(
            "Codex shared continuation source at {source_home} is a new generation, not a verified migration of the persisted legacy identity."
        ));
    }
    assert_required_shared_continuation_entries_prepared_with_error(source_home)?;
    Ok(metadata)
}

fn assert_shared_codex_continuation_generation_prepared(
    platform: &str,
    source_home: &str,
    expected_generation: &str,
) -> Result<(), String> {
    let state = read_overlay_generation_state(platform, source_home)?;
    let SharedContinuationGenerationState::V2(metadata) = state else {
        return Err(format!(
            "Codex shared continuation source at {source_home} changed generations during preparation; refusing to launch persisted session state."
        ));
    };
    if metadata.generation != expected_generation.to_ascii_lowercase() {
        return Err(format!(
            "Codex shared continuation source at {source_home} changed generations during preparation; refusing to launch persisted session state."
        ));
    }
    assert_required_shared_continuation_entries_prepared_with_error(source_home)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SharedContinuationLockSnapshot {
    lock_path: PathBuf,
    token: Option<String>,
    pid: Option<u32>,
    created_at_ms: u64,
    identity: Option<FileIdentity>,
    owner_identity: Option<FileIdentity>,
}

fn system_time_ms(time: Result<std::time::SystemTime, std::io::Error>) -> u64 {
    time.ok()
        .and_then(|time| {
            time.duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|duration| duration.as_millis() as u64)
        })
        .unwrap_or(0)
}

fn read_shared_continuation_lock(
    lock_path: &Path,
) -> Result<Option<SharedContinuationLockSnapshot>, String> {
    let lock_stat = match fs::symlink_metadata(lock_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "Codex continuation lock at {} could not be inspected: {error}",
                lock_path.display()
            ));
        }
    };
    if !lock_stat.is_dir() || lock_stat.file_type().is_symlink() {
        return Err(format!(
            "Codex continuation lock at {} must be a real directory.",
            lock_path.display()
        ));
    }
    let owner_path = lock_path.join(SYNARA_SHARED_CONTINUATION_LOCK_OWNER_FILE);
    let owner_stat = lstat_optional_overlay(&owner_path).map_err(|error| {
        format!("Codex continuation lock owner at {} is unusable: {error}", owner_path.display())
    })?;
    if let Some(owner_stat) = &owner_stat
        && (!owner_stat.is_file() || owner_stat.file_type().is_symlink())
    {
        return Err(format!(
            "Codex continuation lock owner at {} must be a regular file.",
            owner_path.display()
        ));
    }
    #[derive(Default)]
    struct OwnerJson {
        token: Option<String>,
        pid: Option<u32>,
        created_at_ms: Option<u64>,
    }
    let parsed = owner_stat
        .as_ref()
        .and_then(|_| fs::read_to_string(&owner_path).ok())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .map(|value| {
            let object = value.as_object();
            let token = object
                .and_then(|object| object.get("token"))
                .and_then(Value::as_str)
                .filter(|token| !token.is_empty())
                .map(str::to_string);
            let pid = object
                .and_then(|object| object.get("pid"))
                .and_then(Value::as_u64)
                .filter(|pid| *pid > 0 && *pid <= u32::MAX as u64)
                .map(|pid| pid as u32);
            let created_at_ms = object
                .and_then(|object| object.get("createdAtMs"))
                .and_then(Value::as_u64);
            OwnerJson {
                token,
                pid,
                created_at_ms,
            }
        })
        .unwrap_or_default();
    let created_at_ms = parsed.created_at_ms.unwrap_or_else(|| {
        owner_stat
            .as_ref()
            .map(|stat| system_time_ms(stat.modified()))
            .unwrap_or_else(|| system_time_ms(lock_stat.modified()))
    });
    Ok(Some(SharedContinuationLockSnapshot {
        lock_path: lock_path.to_path_buf(),
        token: parsed.token,
        pid: parsed.pid,
        created_at_ms,
        identity: path_identity_follow(lock_path),
        owner_identity: owner_stat
            .as_ref()
            .and_then(|_| path_identity_follow(&owner_path)),
    }))
}

fn same_lock_directory(
    left: &SharedContinuationLockSnapshot,
    right: &SharedContinuationLockSnapshot,
) -> bool {
    left.identity.is_some() && left.identity == right.identity
}

fn same_shared_continuation_lock(
    left: &SharedContinuationLockSnapshot,
    right: &SharedContinuationLockSnapshot,
) -> bool {
    same_lock_directory(left, right)
        && left.token == right.token
        && left.owner_identity == right.owner_identity
}

fn process_is_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if result == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(access: u32, inherit: i32, process_id: u32) -> *mut core::ffi::c_void;
            fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
            fn GetLastError() -> u32;
        }
        let handle = unsafe { OpenProcess(0x1000, 0, pid) };
        if handle.is_null() {
            return unsafe { GetLastError() } == 5;
        }
        unsafe {
            CloseHandle(handle);
        }
        true
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

fn shared_continuation_lock_is_stale(snapshot: &SharedContinuationLockSnapshot) -> bool {
    if let Some(pid) = snapshot.pid {
        return !process_is_alive(pid);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    now.saturating_sub(snapshot.created_at_ms) >= SYNARA_SHARED_CONTINUATION_ORPHAN_LOCK_GRACE_MS
}

fn quarantine_observed_shared_continuation_lock(
    observed: &SharedContinuationLockSnapshot,
) -> Result<bool, String> {
    let quarantine_path = PathBuf::from(format!(
        "{}{}{}",
        observed.lock_path.to_string_lossy(),
        SYNARA_SHARED_CONTINUATION_LOCK_QUARANTINE_INFIX,
        crate::orchestration_engine::uuid_v4()
    ));
    match fs::rename(&observed.lock_path, &quarantine_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(format!(
                "Could not quarantine Codex continuation lock at {}: {error}",
                observed.lock_path.display()
            ));
        }
    }
    let quarantined = read_shared_continuation_lock(&quarantine_path).ok().flatten();
    if let Some(quarantined) = quarantined
        && same_shared_continuation_lock(observed, &quarantined)
    {
        remove_path_force(&quarantine_path).map_err(|error| {
            format!(
                "Could not remove quarantined Codex continuation lock at {}: {error}",
                quarantine_path.display()
            )
        })?;
        return Ok(true);
    }
    let mut restored = false;
    if lstat_optional_overlay(&observed.lock_path)?.is_none()
        && lstat_optional_overlay(&quarantine_path)?.is_some()
    {
        match fs::rename(&quarantine_path, &observed.lock_path) {
            Ok(()) => restored = true,
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(format!(
                    "Could not restore quarantined Codex continuation lock at {}: {error}",
                    quarantine_path.display()
                ));
            }
            Err(_) => {}
        }
    }
    Err(format!(
        "Codex continuation lock changed while quarantining {}; the moved successor was not deleted{}.",
        observed.lock_path.display(),
        if restored {
            " and was restored".to_string()
        } else {
            format!(" and remains at {}", quarantine_path.display())
        }
    ))
}

fn with_shared_continuation_lock<T, F>(
    source_home: &str,
    create_source_home: bool,
    operation: F,
) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String>,
{
    let source_path = Path::new(source_home);
    if create_source_home {
        fs::create_dir_all(source_path).map_err(|error| {
            format!(
                "could not create Codex source home at {source_home}: {error}"
            )
        })?;
    }
    let lock_path = source_path.join(SYNARA_SHARED_CONTINUATION_LOCK_DIRECTORY);
    let started_at = std::time::Instant::now();
    let token = crate::orchestration_engine::uuid_v4();
    let mut ownership: Option<SharedContinuationLockSnapshot> = None;
    while ownership.is_none() {
        let mut created = false;
        match fs::create_dir(&lock_path) {
            Ok(()) => {
                created = true;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o700));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(format!(
                    "could not create Codex continuation lock at {}: {error}",
                    lock_path.display()
                ));
            }
        }
        if created {
            let empty_ownership = read_shared_continuation_lock(&lock_path)?.ok_or_else(|| {
                format!(
                    "Codex continuation lock disappeared after creation at {}.",
                    lock_path.display()
                )
            })?;
            let owner_path = lock_path.join(SYNARA_SHARED_CONTINUATION_LOCK_OWNER_FILE);
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_millis() as u64)
                .unwrap_or(0);
            let owner_content = format!(
                "{{\"token\":{},\"pid\":{},\"createdAtMs\":{}}}\n",
                serde_json::to_string(&token).unwrap_or_else(|_| "\"\"".to_string()),
                std::process::id(),
                now_ms
            );
            let write_result = (|| -> Result<(), String> {
                let mut file = create_private_file_new(&owner_path).map_err(|error| {
                    format!("could not create Codex continuation lock owner: {error}")
                })?;
                use std::io::Write as _;
                file.write_all(owner_content.as_bytes())
                    .map_err(|error| format!("could not write Codex continuation lock owner: {error}"))
            })();
            if let Err(error) = write_result {
                if let Some(current) = read_shared_continuation_lock(&lock_path).ok().flatten()
                    && same_lock_directory(&empty_ownership, &current)
                {
                    let _ = quarantine_observed_shared_continuation_lock(&empty_ownership);
                }
                return Err(error);
            }
            let claimed = read_shared_continuation_lock(&lock_path)?.ok_or_else(|| {
                format!(
                    "Codex continuation lock disappeared during acquisition at {}.",
                    lock_path.display()
                )
            })?;
            if claimed.token.as_deref() != Some(token.as_str())
                || !same_lock_directory(&empty_ownership, &claimed)
            {
                return Err(format!(
                    "Codex continuation lock ownership changed during acquisition at {}; refusing to remove it.",
                    lock_path.display()
                ));
            }
            ownership = Some(claimed);
            break;
        }
        let observed = read_shared_continuation_lock(&lock_path)?;
        if let Some(observed) = &observed
            && shared_continuation_lock_is_stale(observed)
            && quarantine_observed_shared_continuation_lock(observed)?
        {
            continue;
        }
        if started_at.elapsed() >= std::time::Duration::from_millis(SYNARA_SHARED_CONTINUATION_LOCK_TIMEOUT_MS) {
            return Err(format!(
                "Timed out waiting for Codex continuation-state lock at {}.",
                lock_path.display()
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(
            SYNARA_SHARED_CONTINUATION_LOCK_POLL_MS,
        ));
    }
    let ownership = ownership.expect("continuation lock ownership acquired");
    let release = || -> Result<(), String> {
        let observed = read_shared_continuation_lock(&lock_path)?;
        let Some(observed) = observed else {
            return Err(format!(
                "Lost ownership of Codex continuation lock {}; refusing to remove another owner.",
                lock_path.display()
            ));
        };
        if !same_shared_continuation_lock(&ownership, &observed) {
            return Err(format!(
                "Lost ownership of Codex continuation lock {}; refusing to remove another owner.",
                lock_path.display()
            ));
        }
        if !quarantine_observed_shared_continuation_lock(&observed)? {
            return Err(format!(
                "Lost ownership of Codex continuation lock {} during release; no successor was removed.",
                lock_path.display()
            ));
        }
        Ok(())
    };
    match operation() {
        Ok(result) => {
            release()?;
            Ok(result)
        }
        Err(operation_error) => match release() {
            Ok(()) => Err(operation_error),
            Err(release_error) => Err(format!(
                "{operation_error}\nCould not release the Codex continuation lock: {release_error}"
            )),
        },
    }
}

fn read_directory_entries_optional(directory: &Path) -> Result<Vec<String>, String> {
    match fs::read_dir(directory) {
        Ok(entries) => {
            let mut out = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|error| {
                    format!(
                        "could not read directory {}: {error}",
                        directory.display()
                    )
                })?;
                out.push(entry.file_name().to_string_lossy().into_owned());
            }
            Ok(out)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(format!(
            "could not read directory {}: {error}",
            directory.display()
        )),
    }
}

fn prepare_shared_codex_continuation_state(
    platform: &str,
    source_home: &str,
    overlay_home: &str,
    policy: SharedContinuationSourcePolicy,
    expected_generation: Option<&str>,
    allow_legacy_migration: bool,
) -> Result<SharedContinuationGenerationMetadata, String> {
    if policy == SharedContinuationSourcePolicy::RequirePrepared
        && matches!(
            read_overlay_generation_state(platform, source_home)?,
            SharedContinuationGenerationState::Absent
        )
    {
        return Err(format!(
            "Codex shared continuation source at {source_home} is missing or damaged; refusing to recreate persisted session state. Restore the original source home before resuming this thread."
        ));
    }
    with_shared_continuation_lock(
        source_home,
        policy == SharedContinuationSourcePolicy::CreateIfMissing,
        || {
            let initial_state = read_overlay_generation_state(platform, source_home)?;
            let may_create_source_entries = policy
                == SharedContinuationSourcePolicy::CreateIfMissing
                && matches!(initial_state, SharedContinuationGenerationState::Absent);
            if !may_create_source_entries {
                assert_required_shared_continuation_entries_prepared_with_error(source_home)?;
            }
            let mut prepared_metadata = if policy == SharedContinuationSourcePolicy::RequirePrepared {
                Some(require_shared_continuation_generation_metadata(
                    platform,
                    source_home,
                    expected_generation,
                    allow_legacy_migration,
                )?)
            } else {
                None
            };
            fs::create_dir_all(Path::new(overlay_home)).map_err(|error| {
                format!("could not create Codex overlay at {overlay_home}: {error}")
            })?;
            let source_entries = read_directory_entries_optional(Path::new(source_home))?;
            let overlay_entries = read_directory_entries_optional(Path::new(overlay_home))?;
            let mut entry_names = std::collections::BTreeSet::new();
            for entry in CODEX_SHARED_CONTINUATION_DIRECTORIES
                .iter()
                .copied()
                .chain(CODEX_SHARED_CONTINUATION_FILES.iter().copied())
            {
                entry_names.insert(entry.to_string());
            }
            for entry in source_entries {
                if is_shared_continuation_entry(&entry) {
                    entry_names.insert(entry);
                }
            }
            for entry in overlay_entries {
                if is_shared_continuation_entry(&entry) {
                    entry_names.insert(entry);
                }
            }
            let mut migrations = Vec::new();
            for entry_name in entry_names {
                if let Some(migration) = plan_shared_continuation_migration(
                    platform,
                    &entry_name,
                    source_home,
                    overlay_home,
                )? {
                    migrations.push(migration);
                }
            }
            for migration in &migrations {
                if !may_create_source_entries
                    && matches!(
                        migration.action,
                        SharedContinuationMigrationAction::CreateSource
                    )
                {
                    return Err(format!(
                        "Codex shared continuation source at {source_home} became incomplete while preparing '{}'; refusing to recreate persisted session state.",
                        migration.entry_name
                    ));
                }
                execute_shared_continuation_migration(platform, migration)?;
            }
            assert_required_shared_continuation_entries_prepared_with_error(source_home)?;
            if prepared_metadata.is_none() {
                prepared_metadata = Some(ensure_shared_continuation_generation_metadata(
                    platform,
                    source_home,
                )?);
            }
            let metadata = prepared_metadata.expect("prepared metadata");
            assert_shared_codex_continuation_generation_prepared(
                platform,
                source_home,
                &metadata.generation,
            )?;
            let shares = selected_codex_overlay_shares_continuation_state(
                platform,
                source_home,
                overlay_home,
            )
            .map_err(|_| {
                format!(
                    "Codex continuation state at {overlay_home} is not fully linked to {source_home}."
                )
            })?;
            if !shares {
                return Err(format!(
                    "Codex continuation state at {overlay_home} is not fully linked to {source_home}."
                ));
            }
            Ok(metadata)
        },
    )
}

fn link_source_codex_overlay_entries(
    platform: &str,
    source_home: &str,
    overlay_home: &str,
    account_segment: Option<&str>,
    shadow_home: Option<&str>,
    has_dedicated_account_home: bool,
) -> Result<(), String> {
    let _ = platform;
    let entries = match fs::read_dir(source_home) {
        Ok(entries) => entries,
        Err(_) => return Ok(()),
    };
    let mut names = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            return Ok(());
        };
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    let names = prioritize_codex_overlay_entries(names);
    for entry_name in names {
        if entry_name == "config.toml"
            || entry_name == CODEX_LEGACY_SHARED_CONTINUATION_MARKER_FILE
            || entry_name == CODEX_SHARED_CONTINUATION_MARKER_FILE
            || is_shared_continuation_lock_entry(&entry_name)
            || is_codex_sqlite_state_entry(&entry_name)
            || is_shared_continuation_entry(&entry_name)
        {
            continue;
        }
        if account_segment.is_some()
            && CODEX_ACCOUNT_PRIVATE_STATE_FILES.contains(&entry_name.as_str())
            && (shadow_home.is_some() || !has_dedicated_account_home)
        {
            continue;
        }
        let source_path = Path::new(source_home).join(&entry_name);
        let target_path = Path::new(overlay_home).join(&entry_name);
        let Ok(stat) = fs::symlink_metadata(&source_path) else {
            return Ok(());
        };
        if ensure_codex_overlay_symlink(
            &entry_name,
            &source_path,
            &target_path,
            stat.is_dir(),
            false,
        )
        .is_err()
        {
            return Ok(());
        }
    }
    Ok(())
}

fn cleanup_account_overlay_private_aliases(overlay_home: &str) {
    for entry_name in CODEX_ACCOUNT_PRIVATE_STATE_FILES {
        let target_path = Path::new(overlay_home).join(entry_name);
        if let Ok(metadata) = fs::symlink_metadata(&target_path)
            && metadata.file_type().is_symlink()
        {
            let _ = remove_file_force(&target_path);
        }
    }
}

fn link_shadow_codex_private_state(
    shadow_home: &str,
    overlay_home: &str,
) -> Result<(), String> {
    for entry_name in CODEX_ACCOUNT_PRIVATE_STATE_FILES {
        let source_path = Path::new(shadow_home).join(entry_name);
        let source_stat = match fs::symlink_metadata(&source_path) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if source_stat.file_type().is_symlink() {
            return Err(format!(
                "Codex account private state at {} is a symlink; it must be a real file so accounts cannot alias each other's private state.",
                source_path.display()
            ));
        }
        let target_path = Path::new(overlay_home).join(entry_name);
        ensure_codex_overlay_symlink(
            entry_name,
            &source_path,
            &target_path,
            source_stat.is_dir(),
            true,
        )?;
    }
    Ok(())
}

static CODEX_OVERLAY_PREPARATION_LOCK: std::sync::LazyLock<std::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(()));

fn prepare_codex_home_overlay_locked(
    input: &CodexOverlayRequest<'_>,
    policy: SharedContinuationSourcePolicy,
) -> Result<PreparedCodexOverlay, String> {
    let _serialized = CODEX_OVERLAY_PREPARATION_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let platform = input.platform;
    let env = resolved_codex_overlay_environment(input);
    if input
        .codex_import_home
        .is_some_and(|value| !value.is_empty())
    {
        return Err(
            "Codex import overlay preparation is not implemented in this native slice.".to_string(),
        );
    }
    let source_home = resolve_base_codex_home(platform, &env, input.home_dir, input.home_path);
    let source_config_path = Path::new(&source_home).join("config.toml");
    let source_config = match fs::read(&source_config_path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(format!(
                "could not read Codex config.toml at {}: {error}",
                source_config_path.display()
            ));
        }
    };
    validate_codex_sqlite_home_for_overlay(platform, &source_config, &source_home)?;
    let ambient_source = resolve_base_codex_home(platform, &env, input.home_dir, None);
    let has_dedicated_account_home = input
        .home_path
        .map(str::trim)
        .is_some_and(|value| !value.is_empty())
        && !resolved_paths_equal(platform, &source_home, &ambient_source);
    let shadow_home = input
        .shadow_home_path
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| resolve_base_codex_home(platform, &env, input.home_dir, Some(value)));
    if let Some(shadow_home) = &shadow_home {
        if resolved_paths_equal(platform, &source_home, shadow_home) {
            return Err("Codex account shadow home must be different from CODEX_HOME.".to_string());
        }
        if let Ok(shadow_stat) = fs::symlink_metadata(shadow_home) {
            if shadow_stat.file_type().is_symlink() {
                return Err(format!(
                    "Codex account shadow home at {shadow_home} is a symlink; it must be a real directory so accounts cannot alias each other's auth."
                ));
            }
            if let (Ok(shadow_real), Ok(source_real)) = (
                fs::canonicalize(shadow_home),
                fs::canonicalize(&source_home),
            ) && resolved_paths_equal(
                platform,
                &shadow_real.to_string_lossy(),
                &source_real.to_string_lossy(),
            ) {
                return Err(
                    "Codex account shadow home must be different from CODEX_HOME.".to_string()
                );
            }
        }
    }
    let account_segment = codex_overlay_account_segment(
        input.account_id.unwrap_or(""),
        &source_home,
        shadow_home.as_deref(),
    );
    let overlay_home = resolve_synara_codex_home_overlay_path(
        platform,
        &env,
        &source_home,
        account_segment.as_deref(),
    );
    if resolved_paths_equal(platform, &source_home, &overlay_home) {
        let generation = if policy == SharedContinuationSourcePolicy::RequirePrepared {
            let metadata = with_shared_continuation_lock(&source_home, false, || {
                require_shared_continuation_generation_metadata(
                    platform,
                    &source_home,
                    input.expected_shared_continuation_generation,
                    input.allow_legacy_shared_continuation_migration,
                )
            })?;
            Some(metadata.generation)
        } else {
            None
        };
        return Ok(PreparedCodexOverlay {
            source_home,
            overlay_home: None,
            generation,
            source_config,
        });
    }
    let metadata = prepare_shared_codex_continuation_state(
        platform,
        &source_home,
        &overlay_home,
        policy,
        input.expected_shared_continuation_generation,
        input.allow_legacy_shared_continuation_migration,
    )?;
    remove_legacy_codex_overlay_sqlite_links(&overlay_home)?;
    let _ = link_source_codex_overlay_entries(
        platform,
        &source_home,
        &overlay_home,
        account_segment.as_deref(),
        shadow_home.as_deref(),
        has_dedicated_account_home,
    );
    if account_segment.is_some()
        && shadow_home.is_none()
        && !has_dedicated_account_home
    {
        cleanup_account_overlay_private_aliases(&overlay_home);
    }
    if let Some(shadow_home) = &shadow_home {
        link_shadow_codex_private_state(shadow_home, &overlay_home)?;
    }
    write_managed_codex_overlay_config(
        Path::new(&overlay_home),
        &source_config,
        input.append_config_toml,
    )?;
    assert_shared_codex_continuation_generation_prepared(
        platform,
        &source_home,
        &metadata.generation,
    )?;
    Ok(PreparedCodexOverlay {
        source_home,
        overlay_home: Some(overlay_home),
        generation: Some(metadata.generation),
        source_config,
    })
}

/// Upstream `prepareCodexHomeOverlay` (`create-if-missing` policy).
pub(crate) fn prepare_codex_home_overlay(
    input: &CodexOverlayRequest<'_>,
) -> Result<PreparedCodexOverlay, String> {
    prepare_codex_home_overlay_locked(input, SharedContinuationSourcePolicy::CreateIfMissing)
}

/// Upstream `prepareCodexHomeOverlayFromPreparedContinuationSource`: repairs
/// an overlay only when the shared continuation source is already healthy.
pub(crate) fn prepare_codex_home_overlay_from_prepared_continuation_source(
    input: &CodexOverlayRequest<'_>,
) -> Result<PreparedCodexOverlay, String> {
    prepare_codex_home_overlay_locked(input, SharedContinuationSourcePolicy::RequirePrepared)
}

/// Upstream `buildCodexProcessEnv` overlay/environment scoping. Provider
/// credentials stay granted for Codex; Synara control-plane keys are stripped.
pub(crate) fn build_codex_process_env_with_overlay(
    input: &CodexOverlayRequest<'_>,
    skip_home_overlay: bool,
) -> Result<Vec<(String, String)>, String> {
    let platform = input.platform;
    let base_env = resolved_codex_overlay_environment(input);
    let source_home = resolve_base_codex_home(platform, &base_env, input.home_dir, input.home_path);
    let continuation_home = input
        .codex_import_home
        .filter(|value| !value.is_empty())
        .unwrap_or(&source_home);
    let prepared = if skip_home_overlay {
        if let Some(expected) = input.expected_shared_continuation_generation {
            assert_shared_codex_continuation_generation_prepared(
                platform,
                continuation_home,
                expected,
            )?;
        }
        None
    } else if input.expected_shared_continuation_generation.is_some()
        || input.allow_legacy_shared_continuation_migration
    {
        Some(prepare_codex_home_overlay_from_prepared_continuation_source(input)?)
    } else {
        Some(prepare_codex_home_overlay(input)?)
    };
    let direct_account_home = if let Some(shadow) = input
        .shadow_home_path
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(resolve_base_codex_home(platform, &base_env, input.home_dir, Some(shadow)))
    } else {
        input
            .home_path
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|home| resolve_base_codex_home(platform, &base_env, input.home_dir, Some(home)))
    };
    let overlay_home = prepared.as_ref().and_then(|p| p.overlay_home.clone());
    let mut configured_env = base_env;
    if overlay_home.is_some() || direct_account_home.is_some() {
        env_set(
            platform,
            &mut configured_env,
            "CODEX_HOME",
            overlay_home.or(direct_account_home).unwrap_or_default(),
        );
    }
    env_set(
        platform,
        &mut configured_env,
        "CODEX_SQLITE_HOME",
        resolved_native_path(platform, continuation_home),
    );
    Ok(sanitize_provider_child_env(
        "codex",
        platform,
        &configured_env,
    ))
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

    fn codex_instance_key(
        fixture: &Fixture,
        settings: &Value,
        env: &[(String, String)],
        instance_id: &str,
        working_directory: &str,
    ) -> Option<String> {
        let context = fixture.context(settings, env, host_platform());
        recovery_binding_key(
            &context,
            "codex",
            instance_id,
            Some(working_directory),
            Some(working_directory),
        )
    }

    fn write_codex_instance_config(
        fixture: &Fixture,
        instance_id: &str,
        config: Value,
    ) -> Value {
        json!({
            "providers": {
                "codex": {
                    "enabled": true,
                    "binaryPath": fixture.codex_exe.to_string_lossy(),
                    "homePath": ""
                }
            },
            "providerInstances": {
                (instance_id): {
                    "driver": "codex",
                    "enabled": true,
                    "config": config
                }
            }
        })
    }

    fn symlink_directory(original: &Path, link: &Path) {
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(original, link).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(original, link).unwrap();
    }

    fn symlink_file(original: &Path, link: &Path) {
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(original, link).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(original, link).unwrap();
    }

    fn remove_directory_link(path: &Path) {
        #[cfg(windows)]
        fs::remove_dir(path).unwrap();
        #[cfg(unix)]
        fs::remove_file(path).unwrap();
    }

    fn codex_auth_json(account_id: &str) -> String {
        json!({
            "tokens": {
                "access_token": "access",
                "refresh_token": "refresh",
                "account_id": account_id
            }
        })
        .to_string()
    }

    #[test]
    fn codex_overlay_binding_rejects_symlinked_private_homes_and_private_auth() {
        let fixture = Fixture::new("codex-private-home");
        let env = fixture.env();
        let working = fixture.workspace.to_str().unwrap();
        let binary = fixture.codex_exe.to_string_lossy().into_owned();
        let shadow = fixture.root.join("shadow-home");
        fs::create_dir_all(&shadow).unwrap();
        fs::write(shadow.join("auth.json"), codex_auth_json("acct-shadow")).unwrap();
        let shadow_config = json!({
            "shadowHomePath": shadow.to_string_lossy(),
            "binaryPath": binary
        });
        let settings = write_codex_instance_config(&fixture, "codex_work", shadow_config.clone());
        assert!(codex_instance_key(&fixture, &settings, &env, "codex_work", working).is_some());

        let other_auth = fixture.root.join("other-auth.json");
        fs::write(&other_auth, codex_auth_json("acct-other")).unwrap();
        fs::remove_file(shadow.join("auth.json")).unwrap();
        symlink_file(&other_auth, &shadow.join("auth.json"));
        assert!(codex_instance_key(&fixture, &settings, &env, "codex_work", working).is_none());

        let target_real = fixture.root.join("shadow-real");
        fs::create_dir_all(&target_real).unwrap();
        fs::write(target_real.join("auth.json"), codex_auth_json("acct-target")).unwrap();
        let shadow_link = fixture.root.join("shadow-link");
        symlink_directory(&target_real, &shadow_link);
        let link_settings = write_codex_instance_config(
            &fixture,
            "codex_work",
            json!({
                "shadowHomePath": shadow_link.to_string_lossy(),
                "binaryPath": binary
            }),
        );
        assert!(codex_instance_key(&fixture, &link_settings, &env, "codex_work", working).is_none());

        let source = fixture.root.join("source-home");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("auth.json"), codex_auth_json("acct-source")).unwrap();
        let alias_parent = fixture.root.join("aliased-parent");
        symlink_directory(&fixture.root, &alias_parent);
        let aliased_source = alias_parent.join("source-home");
        let alias_settings = write_codex_instance_config(
            &fixture,
            "codex_work",
            json!({
                "homePath": source.to_string_lossy(),
                "shadowHomePath": aliased_source.to_string_lossy(),
                "binaryPath": binary
            }),
        );
        assert!(codex_instance_key(&fixture, &alias_settings, &env, "codex_work", working).is_none());
        let same_settings = write_codex_instance_config(
            &fixture,
            "codex_work",
            json!({
                "homePath": source.to_string_lossy(),
                "shadowHomePath": source.to_string_lossy(),
                "binaryPath": binary
            }),
        );
        assert!(codex_instance_key(&fixture, &same_settings, &env, "codex_work", working).is_none());

        let source_default = fixture.home.join(".codex").to_string_lossy().into_owned();
        let overlay_segment = codex_overlay_account_segment("codex_work", &source_default, None).unwrap();
        let overlay_accounts = fixture.base_dir.join("codex-home-overlay").join("accounts");
        fs::create_dir_all(&overlay_accounts).unwrap();
        let overlay_target = fixture.root.join("overlay-target");
        fs::create_dir_all(&overlay_target).unwrap();
        symlink_directory(&overlay_target, &overlay_accounts.join(&overlay_segment));
        let overlay_settings = write_codex_instance_config(
            &fixture,
            "codex_work",
            json!({ "binaryPath": binary }),
        );
        assert!(codex_instance_key(&fixture, &overlay_settings, &env, "codex_work", working).is_none());
    }

    #[test]
    fn codex_overlay_binding_enforces_observable_auth_store_mode() {
        let fixture = Fixture::new("codex-store-mode");
        let env = fixture.env();
        let working = fixture.workspace.to_str().unwrap();
        let source = fixture.root.join("dedicated-home");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("auth.json"), codex_auth_json("acct-store")).unwrap();
        let settings = write_codex_instance_config(
            &fixture,
            "codex_work",
            json!({
                "homePath": source.to_string_lossy(),
                "binaryPath": fixture.codex_exe.to_string_lossy()
            }),
        );
        let config_path = source.join("config.toml");
        let write_config = |text: &str| fs::write(&config_path, text).unwrap();

        write_config("cli_auth_credentials_store = \"file\"\n");
        assert!(codex_instance_key(&fixture, &settings, &env, "codex_work", working).is_some());
        write_config("cli_auth_credentials_store = \"ephemeral\"\n");
        assert!(codex_instance_key(&fixture, &settings, &env, "codex_work", working).is_some());
        for mode in ["keyring", "auto"] {
            write_config(&format!("cli_auth_credentials_store = \"{mode}\"\n"));
            assert!(codex_instance_key(&fixture, &settings, &env, "codex_work", working).is_none());
        }
        write_config("cli_auth_credentials_store = \"bogus\"\n");
        assert!(codex_instance_key(&fixture, &settings, &env, "codex_work", working).is_none());
        write_config("not valid = [\n");
        assert!(codex_instance_key(&fixture, &settings, &env, "codex_work", working).is_none());
        write_config("profile = \"missing\"\n");
        assert!(codex_instance_key(&fixture, &settings, &env, "codex_work", working).is_none());
        write_config("profile = \"\"\n");
        assert!(codex_instance_key(&fixture, &settings, &env, "codex_work", working).is_none());

        let other_config = fixture.root.join("other-config.toml");
        fs::write(
            &other_config,
            "cli_auth_credentials_store = \"file\"\n",
        )
        .unwrap();
        fs::remove_file(&config_path).unwrap();
        symlink_file(&other_config, &config_path);
        assert!(codex_instance_key(&fixture, &settings, &env, "codex_work", working).is_none());
    }

    #[test]
    fn codex_overlay_binding_enforces_sqlite_home_equality() {
        let fixture = Fixture::new("codex-sqlite-home");
        let env = fixture.env();
        let working = fixture.workspace.to_str().unwrap();
        let source = fixture.root.join("dedicated-home");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("auth.json"), codex_auth_json("acct-sqlite")).unwrap();
        let settings = write_codex_instance_config(
            &fixture,
            "codex_work",
            json!({
                "homePath": source.to_string_lossy(),
                "binaryPath": fixture.codex_exe.to_string_lossy()
            }),
        );
        let config_path = source.join("config.toml");
        let write_config = |text: &str| fs::write(&config_path, text).unwrap();
        let toml_string = |value: &str| serde_json::to_string(value).unwrap();
        let source_text = source.to_string_lossy().into_owned();
        let other = fixture.root.join("other-codex-home").to_string_lossy().into_owned();

        write_config(&format!("sqlite_home = {}\n", toml_string(&source_text)));
        assert!(codex_instance_key(&fixture, &settings, &env, "codex_work", working).is_some());
        write_config(&format!("sqlite_home = {}\n", toml_string(&other)));
        assert!(codex_instance_key(&fixture, &settings, &env, "codex_work", working).is_none());
        write_config("sqlite_home = \"relative/path\"\n");
        assert!(codex_instance_key(&fixture, &settings, &env, "codex_work", working).is_none());
        write_config("sqlite_home = 5\n");
        assert!(codex_instance_key(&fixture, &settings, &env, "codex_work", working).is_none());
        write_config(&format!(
            "profile = \"work\"\nsqlite_home = {}\n\n[profiles.work]\nsqlite_home = {}\n",
            toml_string(&other),
            toml_string(&source_text)
        ));
        assert!(codex_instance_key(&fixture, &settings, &env, "codex_work", working).is_none());
        write_config(&format!(
            "profile = \"work\"\n\n[profiles.work]\nsqlite_home = {}\n",
            toml_string(&other)
        ));
        assert!(codex_instance_key(&fixture, &settings, &env, "codex_work", working).is_some());
    }

    #[test]
    fn codex_prepared_home_binding_detects_replaced_and_retargeted_homes() {
        let fixture = Fixture::new("codex-binding-identity");
        let home = fixture.root.join("bound-home");
        fs::create_dir_all(&home).unwrap();
        let bound = bind_codex_prepared_home_source(&home, true).unwrap();
        assert!(matches!(bound, PreparedHomeSource::Bound { .. }));
        assert!(assert_logical_home_matches_prepared_source(&home, &bound).is_ok());

        let original = fixture.root.join("bound-home-original");
        fs::rename(&home, &original).unwrap();
        fs::create_dir_all(&home).unwrap();
        assert!(assert_logical_home_matches_prepared_source(&home, &bound).is_err());

        let target = fixture.root.join("symlink-target");
        let other = fixture.root.join("retarget-other");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&other).unwrap();
        let link = fixture.root.join("logical-home");
        symlink_directory(&target, &link);
        assert!(bind_codex_prepared_home_source(&link, true).is_err());
        let logical = bind_codex_prepared_home_source(&link, false).unwrap();
        assert!(assert_logical_home_matches_prepared_source(&link, &logical).is_ok());
        remove_directory_link(&link);
        symlink_directory(&other, &link);
        assert!(assert_logical_home_matches_prepared_source(&link, &logical).is_err());
    }

    #[test]
    fn codex_overlay_binding_excludes_inherited_private_import_home() {
        let fixture = Fixture::new("codex-inherited-import");
        let env_base = fixture.env();
        let working = fixture.workspace.to_str().unwrap();
        let shadow = fixture.root.join("shadow-inherited");
        fs::create_dir_all(&shadow).unwrap();
        fs::write(shadow.join("auth.json"), codex_auth_json("acct-shadow")).unwrap();
        let import_home = fixture.root.join("codex-imports");
        let overlay = import_home.join("overlays").join("a".repeat(64));
        fs::create_dir_all(&overlay).unwrap();
        fs::write(
            overlay.join("config.toml"),
            "cli_auth_credentials_store = \"keyring\"\n",
        )
        .unwrap();
        let settings = write_codex_instance_config(
            &fixture,
            "codex_work",
            json!({
                "shadowHomePath": shadow.to_string_lossy(),
                "binaryPath": fixture.codex_exe.to_string_lossy()
            }),
        );
        let clean_key = codex_instance_key(&fixture, &settings, &env_base, "codex_work", working);
        assert!(clean_key.is_some());

        let mut inherited_env = env_base.clone();
        inherited_env.push((
            "CODEX_HOME".to_string(),
            overlay.to_string_lossy().into_owned(),
        ));
        inherited_env.push((
            "CODEX_SQLITE_HOME".to_string(),
            import_home.to_string_lossy().into_owned(),
        ));
        assert_eq!(
            codex_instance_key(&fixture, &settings, &inherited_env, "codex_work", working),
            clean_key
        );

        let stripped = without_inherited_codex_import_home(host_platform(), inherited_env.clone());
        assert!(env_get(host_platform(), &stripped, "CODEX_HOME").is_none());
        assert!(env_get(host_platform(), &stripped, "CODEX_SQLITE_HOME").is_none());

        let mut ordinary_env = env_base.clone();
        ordinary_env.push((
            "CODEX_HOME".to_string(),
            fixture.root.join("custom-codex").to_string_lossy().into_owned(),
        ));
        ordinary_env.push((
            "CODEX_SQLITE_HOME".to_string(),
            fixture.root.join("custom-sqlite").to_string_lossy().into_owned(),
        ));
        let preserved = without_inherited_codex_import_home(host_platform(), ordinary_env);
        assert!(env_get(host_platform(), &preserved, "CODEX_HOME").is_some());
        assert!(env_get(host_platform(), &preserved, "CODEX_SQLITE_HOME").is_some());
    }

    const SHARED_GENERATION: &str = "123e4567-e89b-42d3-a456-426614174000";

    fn write_codex_shared_continuation_source(source: &Path, generation: &str) -> Value {
        fs::create_dir_all(source.join("sessions")).unwrap();
        fs::create_dir_all(source.join("archived_sessions")).unwrap();
        fs::write(source.join("history.jsonl"), "").unwrap();
        fs::write(source.join("session_index.jsonl"), "").unwrap();
        fs::write(
            source.join("config.toml"),
            "cli_auth_credentials_store = \"file\"\n",
        )
        .unwrap();
        fs::write(source.join("auth.json"), codex_auth_json("acct-source")).unwrap();
        json!({
            "version": 2,
            "sourceHomeIdentity": resolve_codex_path_identity(
                host_platform(),
                source.to_str().unwrap(),
            ),
            "generation": generation,
        })
    }

    fn write_codex_shared_continuation_marker(source: &Path, marker: &Value) {
        fs::write(
            source.join(CODEX_SHARED_CONTINUATION_MARKER_FILE),
            marker.to_string(),
        )
        .unwrap();
    }

    fn link_codex_shared_overlay(source: &Path, overlay: &Path) {
        fs::create_dir_all(overlay).unwrap();
        fs::write(overlay.join("config.toml"), "").unwrap();
        for entry in CODEX_SHARED_CONTINUATION_DIRECTORIES.iter().copied() {
            if fs::symlink_metadata(overlay.join(entry)).is_ok() {
                continue;
            }
            symlink_directory(&source.join(entry), &overlay.join(entry));
        }
        for entry in CODEX_SHARED_CONTINUATION_FILES.iter().copied() {
            if fs::symlink_metadata(overlay.join(entry)).is_ok() {
                continue;
            }
            symlink_file(&source.join(entry), &overlay.join(entry));
        }
        if fs::symlink_metadata(overlay.join("auth.json")).is_err() {
            symlink_file(&source.join("auth.json"), &overlay.join("auth.json"));
        }
    }

    fn inherited_codex_env(
        fixture: &Fixture,
        overlay: &Path,
        source: &Path,
    ) -> Vec<(String, String)> {
        let mut env = fixture.env();
        env.push((
            "CODEX_HOME".to_string(),
            overlay.to_string_lossy().into_owned(),
        ));
        env.push((
            "CODEX_SQLITE_HOME".to_string(),
            source.to_string_lossy().into_owned(),
        ));
        env
    }

    fn resolve_inherited_codex_env(
        fixture: &Fixture,
        env: Vec<(String, String)>,
    ) -> Vec<(String, String)> {
        resolve_codex_process_source_environment(
            host_platform(),
            env,
            fixture.home.to_str().unwrap(),
            false,
            false,
            None,
            false,
            false,
        )
    }

    fn prepared_codex_nested_fixture(
        tag: &str,
    ) -> (Fixture, PathBuf, PathBuf, Vec<(String, String)>) {
        let fixture = Fixture::new(tag);
        let source = fixture.root.join("source-home");
        fs::create_dir_all(&source).unwrap();
        let marker = write_codex_shared_continuation_source(&source, SHARED_GENERATION);
        write_codex_shared_continuation_marker(&source, &marker);
        let overlay = fixture.root.join("parent-runtime").join("codex-home-overlay");
        link_codex_shared_overlay(&source, &overlay);
        let env = inherited_codex_env(&fixture, &overlay, &source);
        (fixture, source, overlay, env)
    }

    #[test]
    fn codex_inherited_overlay_resolves_only_a_fully_prepared_shared_source() {
        let (fixture, source, overlay, env) = prepared_codex_nested_fixture("codex-nested-resolve");
        let resolved = resolve_inherited_codex_env(&fixture, env);
        assert_eq!(
            env_get(host_platform(), &resolved, "CODEX_HOME"),
            Some(resolve_codex_path_identity(host_platform(), source.to_str().unwrap()).as_str())
        );
        assert_eq!(
            env_get(host_platform(), &resolved, "CODEX_SQLITE_HOME"),
            Some(source.to_string_lossy().as_ref())
        );

        let default_account = resolve_codex_process_source_environment(
            host_platform(),
            inherited_codex_env(&fixture, &overlay, &source),
            fixture.home.to_str().unwrap(),
            false,
            false,
            Some("default"),
            false,
            false,
        );
        assert_eq!(
            env_get(host_platform(), &default_account, "CODEX_HOME"),
            Some(resolve_codex_path_identity(host_platform(), source.to_str().unwrap()).as_str())
        );

        let overlay_text = overlay.to_string_lossy().into_owned();
        let home_text = fixture.home.to_string_lossy().into_owned();
        for (home_selected, shadow_selected, account, explicit_home, explicit_sqlite) in [
            (true, false, None, false, false),
            (false, true, None, false, false),
            (false, false, Some("work"), false, false),
            (false, false, None, true, false),
            (false, false, None, false, true),
        ] {
            let unchanged = resolve_codex_process_source_environment(
                host_platform(),
                inherited_codex_env(&fixture, &overlay, &source),
                &home_text,
                home_selected,
                shadow_selected,
                account,
                explicit_home,
                explicit_sqlite,
            );
            assert_eq!(
                env_get(host_platform(), &unchanged, "CODEX_HOME"),
                Some(overlay_text.as_str())
            );
        }
    }

    #[test]
    fn codex_inherited_overlay_keeps_unproven_ownership_unresolved() {
        let overlay_text = |overlay: &Path| overlay.to_string_lossy().into_owned();
        let assert_unresolved = |fixture: &Fixture, overlay: &Path, env: Vec<(String, String)>| {
            let resolved = resolve_inherited_codex_env(fixture, env);
            assert_eq!(
                env_get(host_platform(), &resolved, "CODEX_HOME"),
                Some(overlay_text(overlay).as_str())
            );
        };

        let (fixture, source, overlay, env) = prepared_codex_nested_fixture("codex-nested-marker");
        fs::remove_file(source.join(CODEX_SHARED_CONTINUATION_MARKER_FILE)).unwrap();
        assert_unresolved(&fixture, &overlay, env);

        let (fixture, source, overlay, env) = prepared_codex_nested_fixture("codex-nested-version");
        let marker_path = source.join(CODEX_SHARED_CONTINUATION_MARKER_FILE);
        let mut marker: Value =
            serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
        marker["version"] = json!(1);
        fs::write(&marker_path, marker.to_string()).unwrap();
        assert_unresolved(&fixture, &overlay, env);

        let (fixture, source, overlay, env) = prepared_codex_nested_fixture("codex-nested-identity");
        let marker_path = source.join(CODEX_SHARED_CONTINUATION_MARKER_FILE);
        let mut marker: Value =
            serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
        marker["sourceHomeIdentity"] = json!(resolve_codex_path_identity(
            host_platform(),
            overlay.to_str().unwrap()
        ));
        fs::write(&marker_path, marker.to_string()).unwrap();
        assert_unresolved(&fixture, &overlay, env);

        let (fixture, source, overlay, env) = prepared_codex_nested_fixture("codex-nested-generation");
        let marker_path = source.join(CODEX_SHARED_CONTINUATION_MARKER_FILE);
        let mut marker: Value =
            serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
        marker["generation"] = json!("not-a-generation");
        fs::write(&marker_path, marker.to_string()).unwrap();
        assert_unresolved(&fixture, &overlay, env);

        let (fixture, _source, overlay, env) = prepared_codex_nested_fixture("codex-nested-config");
        fs::remove_file(overlay.join("config.toml")).unwrap();
        assert_unresolved(&fixture, &overlay, env);

        let (fixture, _source, overlay, env) =
            prepared_codex_nested_fixture("codex-nested-private-auth");
        fs::remove_file(overlay.join("auth.json")).unwrap();
        fs::write(overlay.join("auth.json"), codex_auth_json("acct-private")).unwrap();
        assert_unresolved(&fixture, &overlay, env);

        let (fixture, _source, overlay, env) = prepared_codex_nested_fixture("codex-nested-archive");
        let other_archive = fixture.root.join("other-archive");
        fs::create_dir_all(&other_archive).unwrap();
        remove_directory_link(&overlay.join("archived_sessions"));
        symlink_directory(&other_archive, &overlay.join("archived_sessions"));
        assert_unresolved(&fixture, &overlay, env);

        let (fixture, source, overlay, env) = prepared_codex_nested_fixture("codex-nested-source-link");
        let archive = source.join("archived_sessions");
        fs::rename(&archive, source.join("archived_sessions-real")).unwrap();
        symlink_directory(&source.join("archived_sessions-real"), &archive);
        assert_unresolved(&fixture, &overlay, env);

        let (fixture, _source, overlay, env) = prepared_codex_nested_fixture("codex-nested-parent-link");
        fs::rename(&overlay, overlay.with_extension("real")).unwrap();
        symlink_directory(&overlay.with_extension("real"), &overlay);
        assert_unresolved(&fixture, &overlay, env);

        let (fixture, _source, overlay, env) = prepared_codex_nested_fixture("codex-nested-name");
        let renamed = fixture.root.join("parent-runtime").join("other-overlay");
        fs::rename(&overlay, &renamed).unwrap();
        assert_unresolved(&fixture, &overlay, env);

        let (fixture, _, overlay, _) = prepared_codex_nested_fixture("codex-nested-same-home");
        let mut shared_env = fixture.env();
        shared_env.push((
            "CODEX_HOME".to_string(),
            overlay.to_string_lossy().into_owned(),
        ));
        shared_env.push((
            "CODEX_SQLITE_HOME".to_string(),
            overlay.to_string_lossy().into_owned(),
        ));
        assert_unresolved(&fixture, &overlay, shared_env);
    }

    #[test]
    fn codex_binding_reads_the_resolved_inherited_source_home() {
        let (fixture, source, _overlay, env) = prepared_codex_nested_fixture("codex-nested-binding");
        let settings = codex_settings(&fixture, &fixture.codex_exe);
        let working = fixture.workspace.to_str().unwrap();
        let inherited_key = codex_key(&fixture, &settings, &env, working).unwrap();

        let canonical_source =
            resolve_codex_path_identity(host_platform(), source.to_str().unwrap());
        let mut direct_env = fixture.env();
        direct_env.push(("CODEX_HOME".to_string(), canonical_source));
        direct_env.push((
            "CODEX_SQLITE_HOME".to_string(),
            source.to_string_lossy().into_owned(),
        ));
        assert_eq!(
            codex_key(&fixture, &settings, &direct_env, working).unwrap(),
            inherited_key
        );
    }

    fn shared_continuation_fixture(
        tag: &str,
    ) -> (Fixture, PathBuf, PathBuf, Vec<(String, String)>) {
        let fixture = Fixture::new(tag);
        let source = fixture.root.join("source-home");
        fs::create_dir_all(&source).unwrap();
        let marker = write_codex_shared_continuation_source(&source, SHARED_GENERATION);
        write_codex_shared_continuation_marker(&source, &marker);
        let runtime = fixture.root.join("runtime");
        let overlay = runtime.join("codex-home-overlay");
        link_codex_shared_overlay(&source, &overlay);
        let mut env = fixture.env();
        env.push((
            "SYNARA_HOME".to_string(),
            runtime.to_string_lossy().into_owned(),
        ));
        (fixture, source, overlay, env)
    }

    fn continuation_input<'a>(
        fixture: &'a Fixture,
        env: &'a [(String, String)],
        home_path: Option<&'a str>,
        shadow_home_path: Option<&'a str>,
        account_id: Option<&'a str>,
        codex_import_home: Option<&'a str>,
    ) -> CodexSharedContinuationInput<'a> {
        CodexSharedContinuationInput {
            platform: host_platform(),
            env,
            home_dir: fixture.home.to_str().unwrap(),
            home_path,
            shadow_home_path,
            account_id,
            explicit_codex_home: false,
            explicit_codex_sqlite_home: false,
            codex_import_home,
        }
    }

    fn shared_continuation_generation(
        fixture: &Fixture,
        env: &[(String, String)],
        home_path: Option<&str>,
        shadow_home_path: Option<&str>,
        account_id: Option<&str>,
        codex_import_home: Option<&str>,
    ) -> Option<String> {
        read_codex_shared_continuation_generation(&continuation_input(
            fixture,
            env,
            home_path,
            shadow_home_path,
            account_id,
            codex_import_home,
        ))
    }

    #[test]
    fn codex_shared_continuation_generation_reads_prepared_source_and_selected_overlay() {
        let (fixture, source, overlay, env) = shared_continuation_fixture("shared-read");
        let source_text = source.to_string_lossy().into_owned();
        assert_eq!(
            shared_continuation_generation(&fixture, &env, Some(&source_text), None, None, None)
                .as_deref(),
            Some(SHARED_GENERATION)
        );
        assert!(is_codex_shared_continuation_state_prepared(&continuation_input(
            &fixture,
            &env,
            Some(&source_text),
            None,
            None,
            None
        )));

        let mut home_env = env.clone();
        home_env.push(("CODEX_HOME".to_string(), source_text.clone()));
        assert_eq!(
            shared_continuation_generation(&fixture, &home_env, None, None, None, None).as_deref(),
            Some(SHARED_GENERATION)
        );

        let runtime = overlay.parent().unwrap().to_string_lossy().into_owned();
        let mut inherited_env = fixture.env();
        inherited_env.push(("SYNARA_HOME".to_string(), runtime));
        inherited_env.push((
            "CODEX_HOME".to_string(),
            overlay.to_string_lossy().into_owned(),
        ));
        inherited_env.push(("CODEX_SQLITE_HOME".to_string(), source_text.clone()));
        assert_eq!(
            shared_continuation_generation(&fixture, &inherited_env, None, None, None, None)
                .as_deref(),
            Some(SHARED_GENERATION)
        );

        let direct_env = fixture.env();
        assert_eq!(
            shared_continuation_generation(
                &fixture,
                &direct_env,
                None,
                None,
                None,
                Some(&source_text)
            )
            .as_deref(),
            Some(SHARED_GENERATION)
        );
        assert_eq!(
            selected_codex_overlay_shares_continuation_state(
                host_platform(),
                &source_text,
                &source_text
            ),
            Ok(true)
        );
    }

    #[test]
    fn codex_shared_continuation_generation_validates_source_config_sqlite_home() {
        let (fixture, source, _overlay, env) = shared_continuation_fixture("shared-config");
        let source_text = source.to_string_lossy().into_owned();
        let config_path = source.join("config.toml");
        let other = fixture
            .root
            .join("other-home")
            .to_string_lossy()
            .into_owned();
        let toml_string = |value: &str| serde_json::to_string(value).unwrap();
        let read = || {
            shared_continuation_generation(&fixture, &env, Some(&source_text), None, None, None)
        };

        fs::write(
            &config_path,
            format!("sqlite_home = {}\n", toml_string(&source_text)),
        )
        .unwrap();
        assert_eq!(read().as_deref(), Some(SHARED_GENERATION));
        fs::write(
            &config_path,
            format!("sqlite_home = {}\n", toml_string(&other)),
        )
        .unwrap();
        assert!(read().is_none());
        fs::write(&config_path, "sqlite_home = \"relative/path\"\n").unwrap();
        assert!(read().is_none());
        fs::write(&config_path, "sqlite_home = 5\n").unwrap();
        assert!(read().is_none());
        fs::write(&config_path, "not valid = [\n").unwrap();
        assert!(read().is_none());
        fs::write(&config_path, "profile = \"missing\"\n").unwrap();
        assert!(read().is_none());
        fs::write(
            &config_path,
            format!(
                "profile = \"work\"\nsqlite_home = {}\n\n[profiles.work]\nsqlite_home = {}\n",
                toml_string(&other),
                toml_string(&source_text)
            ),
        )
        .unwrap();
        assert!(read().is_none());
        fs::write(
            &config_path,
            format!(
                "profile = \"work\"\n\n[profiles.work]\nsqlite_home = {}\n",
                toml_string(&other)
            ),
        )
        .unwrap();
        assert_eq!(read().as_deref(), Some(SHARED_GENERATION));

        let external_config = fixture.root.join("external-config.toml");
        fs::write(
            &external_config,
            format!("sqlite_home = {}\n", toml_string(&source_text)),
        )
        .unwrap();
        fs::remove_file(&config_path).unwrap();
        symlink_file(&external_config, &config_path);
        assert_eq!(read().as_deref(), Some(SHARED_GENERATION));
        fs::remove_file(&config_path).unwrap();
        assert_eq!(read().as_deref(), Some(SHARED_GENERATION));
    }

    #[test]
    fn codex_shared_continuation_generation_validates_prepared_marker_state() {
        let (fixture, source, overlay, env) = shared_continuation_fixture("shared-marker");
        let source_text = source.to_string_lossy().into_owned();
        let marker_path = source.join(CODEX_SHARED_CONTINUATION_MARKER_FILE);
        let base_marker: Value = serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
        let write_marker = |marker: &Value| fs::write(&marker_path, marker.to_string()).unwrap();
        let read = || {
            shared_continuation_generation(&fixture, &env, Some(&source_text), None, None, None)
        };

        let mut migrated = base_marker.clone();
        migrated["migratedFromVersion"] = json!(1);
        write_marker(&migrated);
        assert_eq!(read().as_deref(), Some(SHARED_GENERATION));

        let mut migrated_wrong = base_marker.clone();
        migrated_wrong["migratedFromVersion"] = json!(2);
        write_marker(&migrated_wrong);
        assert!(read().is_none());

        let mut version = base_marker.clone();
        version["version"] = json!(1);
        write_marker(&version);
        assert!(read().is_none());

        let mut identity = base_marker.clone();
        identity["sourceHomeIdentity"] = json!(resolve_codex_path_identity(
            host_platform(),
            overlay.to_string_lossy().as_ref()
        ));
        write_marker(&identity);
        assert!(read().is_none());

        let mut generation = base_marker.clone();
        generation["generation"] = json!("not-a-generation");
        write_marker(&generation);
        assert!(read().is_none());

        let mut uppercase = base_marker.clone();
        uppercase["generation"] = json!(SHARED_GENERATION.to_uppercase());
        write_marker(&uppercase);
        assert_eq!(read().as_deref(), Some(SHARED_GENERATION));

        fs::write(&marker_path, "not json").unwrap();
        assert!(read().is_none());

        fs::remove_file(&marker_path).unwrap();
        fs::create_dir(&marker_path).unwrap();
        assert!(read().is_none());

        fs::remove_dir(&marker_path).unwrap();
        let external_marker = fixture.root.join("external-marker.json");
        fs::write(&external_marker, base_marker.to_string()).unwrap();
        symlink_file(&external_marker, &marker_path);
        assert!(read().is_none());
    }

    #[test]
    fn codex_shared_continuation_generation_requires_prepared_source_entries() {
        let (fixture, source, _overlay, env) = shared_continuation_fixture("shared-entries");
        let source_text = source.to_string_lossy().into_owned();
        let read = || {
            shared_continuation_generation(&fixture, &env, Some(&source_text), None, None, None)
        };
        assert_eq!(read().as_deref(), Some(SHARED_GENERATION));

        fs::remove_dir_all(source.join("sessions")).unwrap();
        assert!(read().is_none());
        fs::write(source.join("sessions"), "not a directory").unwrap();
        assert!(read().is_none());
        fs::remove_file(source.join("sessions")).unwrap();
        let source_alias = fixture.root.join("source-alias");
        fs::create_dir_all(&source_alias).unwrap();
        symlink_directory(&source_alias, &source.join("sessions"));
        assert!(read().is_none());

        let (fixture, source, _overlay, env) = shared_continuation_fixture("shared-history");
        let source_text = source.to_string_lossy().into_owned();
        let read = || {
            shared_continuation_generation(&fixture, &env, Some(&source_text), None, None, None)
        };
        fs::remove_file(source.join("history.jsonl")).unwrap();
        assert!(read().is_none());
        fs::write(source.join("history.jsonl"), "").unwrap();
        assert_eq!(read().as_deref(), Some(SHARED_GENERATION));
        fs::remove_dir(source.join("archived_sessions")).unwrap();
        assert!(read().is_none());
    }

    #[test]
    fn codex_shared_continuation_generation_reads_v2_or_legacy_marker_state_fail_closed() {
        let (fixture, source, _overlay, env) = shared_continuation_fixture("shared-legacy");
        let source_text = source.to_string_lossy().into_owned();
        let marker_path = source.join(CODEX_SHARED_CONTINUATION_MARKER_FILE);
        let legacy_path = source.join(CODEX_LEGACY_SHARED_CONTINUATION_MARKER_FILE);
        let legacy = json!({
            "version": 1,
            "sourceHomeIdentity": resolve_codex_path_identity(host_platform(), &source_text),
        });

        fs::remove_file(&marker_path).unwrap();
        assert_eq!(
            read_shared_continuation_generation_state(host_platform(), &source_text).unwrap(),
            SharedContinuationGenerationState::Absent
        );
        fs::write(&legacy_path, legacy.to_string()).unwrap();
        assert_eq!(
            read_shared_continuation_generation_state(host_platform(), &source_text).unwrap(),
            SharedContinuationGenerationState::Legacy
        );
        assert!(
            shared_continuation_generation(&fixture, &env, Some(&source_text), None, None, None)
                .is_none()
        );

        let mut wrong_legacy = legacy.clone();
        wrong_legacy["version"] = json!(2);
        fs::write(&legacy_path, wrong_legacy.to_string()).unwrap();
        assert!(
            read_shared_continuation_generation_state(host_platform(), &source_text).is_err()
        );
        fs::write(&legacy_path, "not json").unwrap();
        assert!(
            read_shared_continuation_generation_state(host_platform(), &source_text).is_err()
        );
    }

    #[test]
    fn codex_shared_continuation_generation_proves_selected_overlay_sharing() {
        let (fixture, source, overlay, env) = shared_continuation_fixture("shared-overlay");
        let source_text = source.to_string_lossy().into_owned();
        let read = || {
            shared_continuation_generation(&fixture, &env, Some(&source_text), None, None, None)
        };
        assert_eq!(read().as_deref(), Some(SHARED_GENERATION));

        fs::remove_file(overlay.join("history.jsonl")).unwrap();
        assert!(read().is_none());
        symlink_file(&source.join("history.jsonl"), &overlay.join("history.jsonl"));
        assert_eq!(read().as_deref(), Some(SHARED_GENERATION));

        remove_directory_link(&overlay.join("sessions"));
        fs::create_dir_all(overlay.join("sessions")).unwrap();
        assert!(read().is_none());
        fs::remove_dir(overlay.join("sessions")).unwrap();
        symlink_directory(&source.join("sessions"), &overlay.join("sessions"));
        assert_eq!(read().as_deref(), Some(SHARED_GENERATION));

        let other = fixture.root.join("other-sessions");
        fs::create_dir_all(&other).unwrap();
        remove_directory_link(&overlay.join("archived_sessions"));
        symlink_directory(&other, &overlay.join("archived_sessions"));
        assert!(read().is_none());
        remove_directory_link(&overlay.join("archived_sessions"));
        symlink_directory(
            &source.join("archived_sessions"),
            &overlay.join("archived_sessions"),
        );
        assert_eq!(read().as_deref(), Some(SHARED_GENERATION));

        fs::remove_file(overlay.join("auth.json")).unwrap();
        fs::write(overlay.join("auth.json"), codex_auth_json("acct-private")).unwrap();
        assert_eq!(read().as_deref(), Some(SHARED_GENERATION));
    }

    #[test]
    fn codex_shared_continuation_generation_supports_account_overlays_and_dirname_runtime() {
        let fixture = Fixture::new("shared-account");
        let source = fixture.root.join("source-home");
        fs::create_dir_all(&source).unwrap();
        let marker = write_codex_shared_continuation_source(&source, SHARED_GENERATION);
        write_codex_shared_continuation_marker(&source, &marker);
        let shadow = fixture.root.join("shadow-home");
        fs::create_dir_all(&shadow).unwrap();
        fs::write(shadow.join("auth.json"), codex_auth_json("acct-shadow")).unwrap();
        let source_text = source.to_string_lossy().into_owned();
        let shadow_text = shadow.to_string_lossy().into_owned();
        let segment =
            codex_overlay_account_segment("work", &source_text, Some(&shadow_text)).unwrap();
        let runtime = fixture.root.join("runtime");
        let overlay = runtime
            .join("codex-home-overlay")
            .join("accounts")
            .join(&segment);
        link_codex_shared_overlay(&source, &overlay);
        let mut env = fixture.env();
        env.push((
            "SYNARA_HOME".to_string(),
            runtime.to_string_lossy().into_owned(),
        ));
        assert_eq!(
            shared_continuation_generation(
                &fixture,
                &env,
                Some(&source_text),
                Some(&shadow_text),
                Some("work"),
                None
            )
            .as_deref(),
            Some(SHARED_GENERATION)
        );

        let (fixture, source, _overlay, env) = shared_continuation_fixture("shared-dirname");
        let source_text = source.to_string_lossy().into_owned();
        assert_eq!(
            shared_continuation_generation(&fixture, &env, Some(&source_text), None, None, None)
                .as_deref(),
            Some(SHARED_GENERATION)
        );
        let runtime = fixture.root.join(".synara").join("runtime");
        let dirname_env = fixture.env();
        let dirname_overlay = runtime.join("codex-home-overlay");
        link_codex_shared_overlay(&source, &dirname_overlay);
        assert_eq!(
            shared_continuation_generation(
                &fixture,
                &dirname_env,
                Some(&source_text),
                None,
                None,
                None
            )
            .as_deref(),
            Some(SHARED_GENERATION)
        );
    }

    #[test]
    fn codex_shared_continuation_generation_codex_import_home_reads_directly() {
        let (fixture, source, _overlay, env) = shared_continuation_fixture("shared-import-read");
        let source_text = source.to_string_lossy().into_owned();
        fs::write(
            source.join("config.toml"),
            "sqlite_home = \"relative/path\"\n",
        )
        .unwrap();
        assert_eq!(
            shared_continuation_generation(
                &fixture,
                &env,
                Some(&source_text),
                None,
                None,
                Some(&source_text)
            )
            .as_deref(),
            Some(SHARED_GENERATION)
        );
        assert!(
            shared_continuation_generation(&fixture, &env, Some(&source_text), None, None, None)
                .is_none()
        );

        fs::remove_file(source.join(CODEX_SHARED_CONTINUATION_MARKER_FILE)).unwrap();
        assert!(
            shared_continuation_generation(
                &fixture,
                &env,
                None,
                None,
                None,
                Some(&source_text)
            )
            .is_none()
        );
    }

    #[test]
    fn codex_continuation_identity_parses_upstream_shapes() {
        let generation = "123e4567-e89b-42d3-a456-426614174000";
        assert_eq!(
            parse_codex_shared_continuation_identity(&format!(
                "codex:shared-v2:{generation}:C:\\Users\\Ada\\.codex"
            )),
            Some(ParsedCodexSharedContinuationIdentity::V2 {
                generation: generation.to_string(),
                source_identity: r"C:\Users\Ada\.codex".to_string(),
                private_import: false,
            })
        );
        let uppercase_generation = "123E4567-E89B-42D3-A456-426614174000";
        assert_eq!(
            parse_codex_shared_continuation_identity(&format!(
                "codex:import-v1:{uppercase_generation}:/source"
            )),
            Some(ParsedCodexSharedContinuationIdentity::V2 {
                generation: generation.to_string(),
                source_identity: "/source".to_string(),
                private_import: true,
            })
        );
        assert_eq!(
            parse_codex_shared_continuation_identity("codex:shared-v1:/legacy/source"),
            Some(ParsedCodexSharedContinuationIdentity::V1 {
                source_identity: "/legacy/source".to_string(),
            })
        );
        assert!(parse_codex_shared_continuation_identity("codex:shared-v2:bad:/source").is_none());
        assert!(parse_codex_shared_continuation_identity("codex:shared-v2:123e4567-e89b-42d3-a456-426614174000:").is_none());
        assert!(parse_codex_shared_continuation_identity("codex:shared-v1:").is_none());
        assert_eq!(
            codex_shared_continuation_generation(Some(&format!(
                "codex:shared-v2:{generation}:/source"
            ))),
            Some(generation.to_string())
        );
        assert!(codex_shared_continuation_identity_is_safe_migration(
            "codex:shared-v1:/source",
            Some(&format!("codex:shared-v2:{generation}:/source")),
        ));
        assert!(!codex_shared_continuation_identity_is_safe_migration(
            "codex:shared-v1:/source",
            Some(&format!("codex:import-v1:{generation}:/source")),
        ));
        assert!(!codex_shared_continuation_identity_is_safe_migration(
            "codex:shared-v1:/source",
            Some(&format!("codex:shared-v2:{generation}:/other")),
        ));
    }

    #[test]
    fn codex_continuation_identity_for_instance_maps_codex_start_options() {
        let fixture = Fixture::new("identity-instance");
        let settings = codex_settings(&fixture, &fixture.codex_exe);
        let instance = crate::provider_instances::derive_instances(&settings)
            .into_iter()
            .find(|candidate| candidate.driver == "codex" && candidate.is_default)
            .unwrap();
        let runtime = fixture.root.join("runtime");
        let mut base_env = fixture.env();
        base_env.push((
            "SYNARA_HOME".to_string(),
            runtime.to_string_lossy().into_owned(),
        ));
        let overlay = runtime.join("codex-home-overlay");
        let expected = format!(
            "codex:overlay-v1:{}",
            resolve_codex_path_identity(host_platform(), overlay.to_string_lossy().as_ref())
        );
        assert_eq!(
            codex_continuation_identity_for_instance(
                host_platform(),
                &base_env,
                fixture.home.to_str().unwrap(),
                &instance,
            ),
            Some(expected)
        );
    }

    #[test]
    fn codex_continuation_identity_resolves_inherited_selected_and_account_overlays() {
        let (fixture, source, overlay, env) = shared_continuation_fixture("identity-overlay");
        let source_text = source.to_string_lossy().into_owned();
        let source_identity = resolve_codex_path_identity(host_platform(), &source_text);
        let expected_shared = format!("codex:shared-v2:{SHARED_GENERATION}:{source_identity}");
        assert_eq!(
            codex_continuation_identity_for_input(&continuation_input(
                &fixture,
                &env,
                Some(&source_text),
                None,
                None,
                None
            ))
            .as_deref(),
            Some(expected_shared.as_str())
        );

        let runtime = overlay.parent().unwrap().to_string_lossy().into_owned();
        let mut inherited_env = fixture.env();
        inherited_env.push(("SYNARA_HOME".to_string(), runtime));
        inherited_env.push((
            "CODEX_HOME".to_string(),
            overlay.to_string_lossy().into_owned(),
        ));
        inherited_env.push(("CODEX_SQLITE_HOME".to_string(), source_text.clone()));
        assert_eq!(
            codex_continuation_identity_for_input(&continuation_input(
                &fixture,
                &inherited_env,
                None,
                None,
                None,
                None
            ))
            .as_deref(),
            Some(expected_shared.as_str())
        );

        fs::remove_file(source.join(CODEX_SHARED_CONTINUATION_MARKER_FILE)).unwrap();
        let overlay_identity = resolve_codex_path_identity(
            host_platform(),
            overlay.to_string_lossy().as_ref(),
        );
        let expected_overlay = format!("codex:overlay-v1:{overlay_identity}");
        assert_eq!(
            codex_continuation_identity_for_input(&continuation_input(
                &fixture,
                &env,
                Some(&source_text),
                None,
                None,
                None
            ))
            .as_deref(),
            Some(expected_overlay.as_str())
        );

        let fixture = Fixture::new("identity-account");
        let source = fixture.root.join("source-home");
        fs::create_dir_all(&source).unwrap();
        let marker = write_codex_shared_continuation_source(&source, SHARED_GENERATION);
        write_codex_shared_continuation_marker(&source, &marker);
        let shadow = fixture.root.join("shadow-home");
        fs::create_dir_all(&shadow).unwrap();
        fs::write(shadow.join("auth.json"), codex_auth_json("acct-shadow")).unwrap();
        let source_text = source.to_string_lossy().into_owned();
        let shadow_text = shadow.to_string_lossy().into_owned();
        let segment =
            codex_overlay_account_segment("work", &source_text, Some(&shadow_text)).unwrap();
        let runtime = fixture.root.join("runtime");
        let overlay = runtime
            .join("codex-home-overlay")
            .join("accounts")
            .join(segment);
        link_codex_shared_overlay(&source, &overlay);
        let mut env = fixture.env();
        env.push((
            "SYNARA_HOME".to_string(),
            runtime.to_string_lossy().into_owned(),
        ));
        let expected = format!(
            "codex:shared-v2:{SHARED_GENERATION}:{}",
            resolve_codex_path_identity(host_platform(), &source_text)
        );
        assert_eq!(
            codex_continuation_identity_for_input(&continuation_input(
                &fixture,
                &env,
                Some(&source_text),
                Some(&shadow_text),
                Some("work"),
                None
            ))
            .as_deref(),
            Some(expected.as_str())
        );
    }

    #[test]
    fn codex_continuation_identity_reads_import_home_directly() {
        let (fixture, source, _overlay, env) = shared_continuation_fixture("identity-import");
        let source_text = source.to_string_lossy().into_owned();
        let import_home = fixture.root.join("codex-imports");
        fs::create_dir_all(&import_home).unwrap();
        let marker = write_codex_shared_continuation_source(&import_home, SHARED_GENERATION);
        write_codex_shared_continuation_marker(&import_home, &marker);
        let import_text = import_home.to_string_lossy().into_owned();
        let storage = serde_json::to_string(&json!([
            resolve_codex_path_identity(host_platform(), &import_text),
            resolve_codex_path_identity(host_platform(), &source_text),
        ]))
        .unwrap();
        let expected = format!("codex:import-v1:{SHARED_GENERATION}:{storage}");
        let identity = codex_continuation_identity_for_input(&continuation_input(
            &fixture,
            &env,
            Some(&source_text),
            None,
            None,
            Some(&import_text),
        ));
        assert_eq!(identity.as_deref(), Some(expected.as_str()));
        assert_eq!(
            parse_codex_shared_continuation_identity(identity.as_deref().unwrap())
                .and_then(|parsed| match parsed {
                    ParsedCodexSharedContinuationIdentity::V2 {
                        generation,
                        private_import,
                        ..
                    } => Some((generation, private_import)),
                    ParsedCodexSharedContinuationIdentity::V1 { .. } => None,
                }),
            Some((SHARED_GENERATION.to_string(), true))
        );

        fs::remove_file(import_home.join(CODEX_SHARED_CONTINUATION_MARKER_FILE)).unwrap();
        assert!(
            codex_continuation_identity_for_input(&continuation_input(
                &fixture,
                &env,
                Some(&source_text),
                None,
                None,
                Some(&import_text),
            ))
            .is_none()
        );
    }

    #[test]
    fn codex_overlay_binding_requires_prepared_shared_continuation_for_overlay_auth() {
        let fixture = Fixture::new("codex-overlay-continuation");
        let env = fixture.env();
        let working = fixture.workspace.to_str().unwrap();
        let source = fixture.home.join(".codex");
        fs::create_dir_all(&source).unwrap();
        let marker = write_codex_shared_continuation_source(&source, SHARED_GENERATION);
        write_codex_shared_continuation_marker(&source, &marker);
        let settings = write_codex_instance_config(
            &fixture,
            "codex_work",
            json!({ "binaryPath": fixture.codex_exe.to_string_lossy() }),
        );
        assert!(codex_instance_key(&fixture, &settings, &env, "codex_work", working).is_none());

        let source_text = source.to_string_lossy().into_owned();
        let segment = codex_overlay_account_segment("codex_work", &source_text, None).unwrap();
        let overlay = fixture
            .base_dir
            .join("codex-home-overlay")
            .join("accounts")
            .join(segment);
        link_codex_shared_overlay(&source, &overlay);
        fs::remove_file(overlay.join("auth.json")).unwrap();
        fs::write(overlay.join("auth.json"), codex_auth_json("acct-overlay")).unwrap();
        assert!(codex_instance_key(&fixture, &settings, &env, "codex_work", working).is_some());
    }

    #[test]
    fn claude_continuation_identity_matches_upstream_home_spellings() {
        let fixture = Fixture::new("claude-identity-spellings");
        let home = fixture.home.to_string_lossy().into_owned();
        let env = fixture.env();
        let expected_home = fixture.home.join(".claude-work");
        let expected_root = expected_home.join(".claude");
        let expected = format!(
            "claudeAgent:{}",
            resolve_codex_path_identity(host_platform(), expected_root.to_string_lossy().as_ref())
        );
        let windows_spelling = json!({"claudeAgent": {"homePath": "~\\.claude-work"}});
        let unix_spelling = json!({"claudeAgent": {"homePath": "~/.claude-work"}});
        let absolute_spelling = json!({
            "claudeAgent": {"homePath": expected_home.to_string_lossy()}
        });
        assert_eq!(
            claude_continuation_identity(host_platform(), &env, &home, Some(&windows_spelling)),
            expected
        );
        assert_eq!(
            claude_continuation_identity(host_platform(), &env, &home, Some(&unix_spelling)),
            expected
        );
        assert_eq!(
            claude_continuation_identity(host_platform(), &env, &home, Some(&absolute_spelling)),
            expected
        );

        let default_root = fixture.home.join(".claude");
        let default_expected = format!(
            "claudeAgent:{}",
            resolve_codex_path_identity(host_platform(), default_root.to_string_lossy().as_ref())
        );
        assert_eq!(
            claude_continuation_identity(host_platform(), &env, &home, None),
            default_expected
        );
        assert_eq!(
            claude_continuation_identity(host_platform(), &[], &home, None),
            default_expected
        );

        let other_home = fixture.root.join("other-home");
        fs::create_dir_all(&other_home).unwrap();
        let mut other_env = env.clone();
        other_env.push((
            "HOME".to_string(),
            other_home.to_string_lossy().into_owned(),
        ));
        let other_expected = format!(
            "claudeAgent:{}",
            resolve_codex_path_identity(
                host_platform(),
                other_home.join(".claude").to_string_lossy().as_ref()
            )
        );
        assert_eq!(
            claude_continuation_identity(host_platform(), &other_env, &home, None),
            other_expected
        );
    }

    #[test]
    fn claude_continuation_identity_matches_claude_config_dir_precedence() {
        let fixture = Fixture::new("claude-identity-precedence");
        let home = fixture.home.to_string_lossy().into_owned();
        let inherited = fixture.root.join("inherited");
        let base_env = vec![
            ("HOME".to_string(), home.clone()),
            (
                "CLAUDE_CONFIG_DIR".to_string(),
                inherited.to_string_lossy().into_owned(),
            ),
        ];
        let explicit_home = json!({"claudeAgent": {"homePath": "~/work-home"}});
        let explicit_root = fixture.home.join("work-home").join(".claude");
        assert_eq!(
            claude_continuation_identity(
                host_platform(),
                &base_env,
                &home,
                Some(&explicit_home)
            ),
            format!(
                "claudeAgent:{}",
                resolve_codex_path_identity(
                    host_platform(),
                    explicit_root.to_string_lossy().as_ref()
                )
            )
        );

        let explicit_home_env = json!({
            "claudeAgent": {
                "homePath": "~/work-home",
                "environment": {"CLAUDE_CONFIG_DIR": "~/custom-cfg"}
            }
        });
        let explicit_config_root = fixture.home.join("work-home").join("custom-cfg");
        assert_eq!(
            claude_continuation_identity(
                host_platform(),
                &base_env,
                &home,
                Some(&explicit_home_env)
            ),
            format!(
                "claudeAgent:{}",
                resolve_codex_path_identity(
                    host_platform(),
                    explicit_config_root.to_string_lossy().as_ref()
                )
            )
        );

        let inherited_options = json!({"claudeAgent": {}});
        assert_eq!(
            claude_continuation_identity(
                host_platform(),
                &base_env,
                &home,
                Some(&inherited_options)
            ),
            format!(
                "claudeAgent:{}",
                resolve_codex_path_identity(host_platform(), inherited.to_string_lossy().as_ref())
            )
        );

        let selected_env = json!({
            "claudeAgent": {
                "environment": {"CLAUDE_CONFIG_DIR": "~/selected-cfg"}
            }
        });
        let selected_root = fixture.home.join("selected-cfg");
        assert_eq!(
            claude_continuation_identity(
                host_platform(),
                &base_env,
                &home,
                Some(&selected_env)
            ),
            format!(
                "claudeAgent:{}",
                resolve_codex_path_identity(
                    host_platform(),
                    selected_root.to_string_lossy().as_ref()
                )
            )
        );
    }

    #[test]
    fn claude_continuation_identity_for_instance_maps_claude_start_options() {
        let fixture = Fixture::new("claude-identity-instance");
        let home = fixture.home.to_string_lossy().into_owned();
        let env = fixture.env();
        let settings = json!({
            "providers": {
                "claudeAgent": {"enabled": true, "homePath": "~/claude-home"}
            },
            "providerInstances": {}
        });
        let instance = crate::provider_instances::derive_instances(&settings)
            .into_iter()
            .find(|candidate| candidate.driver == "claudeAgent" && candidate.is_default)
            .unwrap();
        assert_eq!(
            claude_provider_start_options(&instance),
            Some(json!({"claudeAgent": {"homePath": "~/claude-home"}}))
        );
        let expected_root = fixture.home.join("claude-home").join(".claude");
        assert_eq!(
            claude_continuation_identity_for_instance(host_platform(), &env, &home, &instance),
            Some(format!(
                "claudeAgent:{}",
                resolve_codex_path_identity(
                    host_platform(),
                    expected_root.to_string_lossy().as_ref()
                )
            ))
        );

        let instance_settings = json!({
            "providers": {"claudeAgent": {"enabled": true}},
            "providerInstances": {
                "claude_work": {
                    "driver": "claudeAgent",
                    "enabled": true,
                    "config": {
                        "binaryPath": "claude",
                        "profileDir": "~/profile",
                        "configDir": "~/cfg",
                        "secureStorageDir": "~/secure",
                        "homePath": "~/acct"
                    },
                    "environment": [{"name": "FOO", "value": "bar"}]
                }
            }
        });
        let work = crate::provider_instances::derive_instances(&instance_settings)
            .into_iter()
            .find(|candidate| candidate.instance_id == "claude_work")
            .unwrap();
        assert_eq!(
            claude_provider_start_options(&work),
            Some(json!({
                "claudeAgent": {
                    "environment": {
                        "CLAUDE_CONFIG_DIR": "~/cfg",
                        "CLAUDE_SECURESTORAGE_CONFIG_DIR": "~/secure",
                        "FOO": "bar"
                    },
                    "homePath": "~/acct"
                }
            }))
        );
        let work_root = fixture.home.join("acct").join("cfg");
        assert_eq!(
            claude_continuation_identity_for_instance(host_platform(), &env, &home, &work),
            Some(format!(
                "claudeAgent:{}",
                resolve_codex_path_identity(host_platform(), work_root.to_string_lossy().as_ref())
            ))
        );
    }

    #[test]
    fn claude_continuation_owning_options_ignores_behavior_and_default_binary() {
        let redacted = json!({
            "claudeAgent": {
                "homePath": "/a",
                "environment": {},
                "enableArtifacts": true,
                "maxThinkingTokens": 4096,
                "permissionMode": "acceptEdits",
                "binaryPath": "claude"
            }
        });
        assert_eq!(
            claude_continuation_owning_options(Some(&redacted)),
            Some(json!({"homePath": "/a", "environment": {}}))
        );
        let custom = json!({
            "claudeAgent": {"homePath": "/a", "binaryPath": "/custom/claude"}
        });
        assert_eq!(
            claude_continuation_owning_options(Some(&custom)),
            Some(json!({"homePath": "/a", "binaryPath": "/custom/claude"}))
        );
        let behavior_only = json!({"claudeAgent": {"enableArtifacts": true}});
        assert_eq!(
            claude_continuation_owning_options(Some(&behavior_only)),
            None
        );
    }

    #[test]
    fn codex_continuation_options_normalize_home_environment_and_start_options() {
        let fixture = Fixture::new("codex-options-equivalent");
        let home = fixture.home.to_str().unwrap();
        let runtime = fixture.root.join("runtime");
        let runtime_text = runtime.to_string_lossy().into_owned();
        let work_home = fixture.home.join(".codex-work");
        let expected_overlay = runtime.join("codex-home-overlay");
        let expected = format!(
            "codex:overlay-v1:{}",
            resolve_codex_path_identity(
                host_platform(),
                expected_overlay.to_string_lossy().as_ref()
            )
        );
        let base_env = fixture.env();
        let unix_options = json!({
            "codex": {"homePath": "~/.codex-work", "environment": {"SYNARA_HOME": runtime_text}}
        });
        let windows_options = json!({
            "codex": {"homePath": "~\\.codex-work", "environment": {"SYNARA_HOME": runtime_text}}
        });
        let absolute_options = json!({
            "codex": {"homePath": work_home.to_string_lossy(), "environment": {"SYNARA_HOME": runtime_text}}
        });
        let empty_fields_options = json!({
            "codex": {
                "homePath": work_home.to_string_lossy(),
                "shadowHomePath": "",
                "accountId": "",
                "environment": {"SYNARA_HOME": runtime_text}
            }
        });
        for options in [
            &unix_options,
            &windows_options,
            &absolute_options,
            &empty_fields_options,
        ] {
            assert_eq!(
                codex_continuation_identity(host_platform(), &base_env, home, Some(options), None)
                    .as_deref(),
                Some(expected.as_str())
            );
        }
        let mut env_with_runtime = base_env.clone();
        env_with_runtime.push(("SYNARA_HOME".to_string(), runtime_text.clone()));
        let base_env_options = json!({"codex": {"homePath": "~/.codex-work"}});
        assert_eq!(
            codex_continuation_identity(
                host_platform(),
                &env_with_runtime,
                home,
                Some(&base_env_options),
                None,
            )
            .as_deref(),
            Some(expected.as_str())
        );
        let mut ambient_env = base_env.clone();
        ambient_env.push((
            "SYNARA_HOME".to_string(),
            fixture
                .root
                .join("ambient-runtime")
                .to_string_lossy()
                .into_owned(),
        ));
        ambient_env.push((
            "CODEX_HOME".to_string(),
            fixture
                .root
                .join("ambient-codex")
                .to_string_lossy()
                .into_owned(),
        ));
        assert_eq!(
            codex_continuation_identity(
                host_platform(),
                &ambient_env,
                home,
                Some(&absolute_options),
                None,
            )
            .as_deref(),
            Some(expected.as_str())
        );

        let instance_settings = json!({
            "providers": {"codex": {"enabled": true}},
            "providerInstances": {
                "codex_work": {
                    "driver": "codex",
                    "enabled": true,
                    "config": {
                        "binaryPath": "codex",
                        "profileDir": "~/profile",
                        "homePath": "~/home",
                        "shadowHomePath": "~/shadow",
                        "accountId": "acct"
                    },
                    "environment": [{"name": "FOO", "value": "bar"}]
                }
            }
        });
        let work = crate::provider_instances::derive_instances(&instance_settings)
            .into_iter()
            .find(|candidate| candidate.instance_id == "codex_work")
            .unwrap();
        assert_eq!(
            codex_provider_start_options(&work),
            Some(json!({"codex": {
                "environment": {"FOO": "bar"},
                "homePath": "~/home",
                "shadowHomePath": "~/shadow",
                "accountId": "acct"
            }}))
        );
        let profile_settings = json!({
            "providers": {"codex": {"enabled": true}},
            "providerInstances": {
                "codex_profile": {
                    "driver": "codex",
                    "enabled": true,
                    "config": {"binaryPath": "codex", "profileDir": "~/profile"}
                }
            }
        });
        let profile = crate::provider_instances::derive_instances(&profile_settings)
            .into_iter()
            .find(|candidate| candidate.instance_id == "codex_profile")
            .unwrap();
        assert_eq!(
            codex_provider_start_options(&profile),
            Some(json!({"codex": {
                "environment": {},
                "homePath": "~/profile",
                "accountId": "codex_profile"
            }}))
        );
    }

    #[test]
    fn codex_continuation_options_key_account_overlays_and_preparation_input() {
        let fixture = Fixture::new("codex-options-shared");
        let source = fixture.root.join("source-home");
        fs::create_dir_all(&source).unwrap();
        let marker = write_codex_shared_continuation_source(&source, SHARED_GENERATION);
        write_codex_shared_continuation_marker(&source, &marker);
        let runtime = fixture.root.join("runtime");
        let runtime_text = runtime.to_string_lossy().into_owned();
        let source_text = source.to_string_lossy().into_owned();
        let shadow_personal = fixture.root.join("shadow-personal");
        let shadow_work = fixture.root.join("shadow-work");
        for shadow in [&shadow_personal, &shadow_work] {
            fs::create_dir_all(shadow).unwrap();
            fs::write(shadow.join("auth.json"), codex_auth_json("acct-shadow")).unwrap();
        }
        let personal_text = shadow_personal.to_string_lossy().into_owned();
        let work_text = shadow_work.to_string_lossy().into_owned();
        let options = |account: &str, shadow: &str| {
            json!({"codex": {
                "homePath": source_text,
                "shadowHomePath": shadow,
                "accountId": account,
                "environment": {"SYNARA_HOME": runtime_text},
            }})
        };
        let personal = options("personal", &personal_text);
        let work = options("work", &work_text);
        let base_env = fixture.env();
        let home = fixture.home.to_str().unwrap();
        let before_personal =
            codex_continuation_identity(host_platform(), &base_env, home, Some(&personal), None)
                .unwrap();
        let before_work =
            codex_continuation_identity(host_platform(), &base_env, home, Some(&work), None)
                .unwrap();
        assert_ne!(before_personal, before_work);
        assert!(before_personal.starts_with("codex:overlay-v1:"));
        assert!(before_work.starts_with("codex:overlay-v1:"));

        let overlay_for = |account: &str, shadow: &str| {
            let segment = codex_overlay_account_segment(account, &source_text, Some(shadow)).unwrap();
            runtime
                .join("codex-home-overlay")
                .join("accounts")
                .join(segment)
        };
        link_codex_shared_overlay(&source, &overlay_for("personal", &personal_text));
        let personal_after =
            codex_continuation_identity(host_platform(), &base_env, home, Some(&personal), None)
                .unwrap();
        let work_before_shared =
            codex_continuation_identity(host_platform(), &base_env, home, Some(&work), None)
                .unwrap();
        assert_ne!(personal_after, work_before_shared);
        let expected_shared = format!(
            "codex:shared-v2:{SHARED_GENERATION}:{}",
            resolve_codex_path_identity(host_platform(), &source_text)
        );
        assert_eq!(personal_after, expected_shared);
        link_codex_shared_overlay(&source, &overlay_for("work", &work_text));
        let work_after =
            codex_continuation_identity(host_platform(), &base_env, home, Some(&work), None)
                .unwrap();
        assert_eq!(personal_after, work_after);

        let mut env_with_runtime = base_env.clone();
        env_with_runtime.push(("SYNARA_HOME".to_string(), runtime_text.clone()));
        let personal_without_env = json!({"codex": {
            "homePath": source_text,
            "shadowHomePath": personal_text,
            "accountId": "personal",
        }});
        assert_eq!(
            codex_continuation_identity(
                host_platform(),
                &env_with_runtime,
                home,
                Some(&personal_without_env),
                None,
            )
            .as_deref(),
            Some(personal_after.as_str())
        );

        let preparation = codex_continuation_preparation_input(
            host_platform(),
            &base_env,
            home,
            Some(&personal),
            Some(&expected_shared),
            None,
        )
        .unwrap();
        assert_eq!(preparation.home_path.as_deref(), Some(source_text.as_str()));
        assert_eq!(
            preparation.shadow_home_path.as_deref(),
            Some(personal_text.as_str())
        );
        assert_eq!(preparation.account_id.as_deref(), Some("personal"));
        assert_eq!(
            preparation
                .expected_shared_continuation_generation
                .as_deref(),
            Some(SHARED_GENERATION)
        );
        assert!(!preparation.allow_legacy_shared_continuation_migration);
        assert_eq!(preparation.codex_import_home, None);
        assert_eq!(
            env_get(host_platform(), &preparation.env, "SYNARA_HOME"),
            Some(runtime_text.as_str())
        );
        assert!(
            preparation
                .explicit_provider_environment
                .as_ref()
                .is_some_and(|environment| environment
                    .contains(&("SYNARA_HOME".to_string(), runtime_text.clone())))
        );
        assert!(!preparation.explicit_codex_home);
        assert!(!preparation.explicit_codex_sqlite_home);

        let legacy_identity = format!(
            "codex:shared-v1:{}",
            resolve_codex_path_identity(host_platform(), &source_text)
        );
        let legacy_preparation = codex_continuation_preparation_input(
            host_platform(),
            &base_env,
            home,
            Some(&personal),
            Some(&legacy_identity),
            None,
        )
        .unwrap();
        assert_eq!(
            legacy_preparation.expected_shared_continuation_generation,
            None
        );
        assert!(legacy_preparation.allow_legacy_shared_continuation_migration);

        let other_identity = format!(
            "codex:shared-v2:{SHARED_GENERATION}:{}",
            resolve_codex_path_identity(
                host_platform(),
                fixture.root.join("other-source").to_string_lossy().as_ref()
            )
        );
        let other_preparation = codex_continuation_preparation_input(
            host_platform(),
            &base_env,
            home,
            Some(&personal),
            Some(&other_identity),
            None,
        )
        .unwrap();
        assert_eq!(
            other_preparation.expected_shared_continuation_generation,
            None
        );
        assert!(!other_preparation.allow_legacy_shared_continuation_migration);

        let explicit_options = json!({"codex": {
            "homePath": source_text,
            "environment": {
                "SYNARA_HOME": runtime_text,
                "CODEX_HOME": source_text,
                "CODEX_SQLITE_HOME": source_text
            }
        }});
        let explicit_preparation = codex_continuation_preparation_input(
            host_platform(),
            &base_env,
            home,
            Some(&explicit_options),
            None,
            None,
        )
        .unwrap();
        assert!(explicit_preparation.explicit_codex_home);
        assert!(explicit_preparation.explicit_codex_sqlite_home);
    }

    #[test]
    fn codex_continuation_options_use_import_home_and_reject_import_drift() {
        let fixture = Fixture::new("codex-options-import");
        let source = fixture.root.join("source-home");
        let import_home = fixture.root.join("codex-imports");
        for directory in [&source, &import_home] {
            fs::create_dir_all(directory).unwrap();
        }
        let source_marker = write_codex_shared_continuation_source(&source, SHARED_GENERATION);
        write_codex_shared_continuation_marker(&source, &source_marker);
        let import_marker = write_codex_shared_continuation_source(&import_home, SHARED_GENERATION);
        write_codex_shared_continuation_marker(&import_home, &import_marker);
        let source_text = source.to_string_lossy().into_owned();
        let import_text = import_home.to_string_lossy().into_owned();
        let options = json!({"codex": {"homePath": source_text}});
        let storage = serde_json::to_string(&json!([
            resolve_codex_path_identity(host_platform(), &import_text),
            resolve_codex_path_identity(host_platform(), &source_text),
        ]))
        .unwrap();
        let expected = format!("codex:import-v1:{SHARED_GENERATION}:{storage}");
        let base_env = fixture.env();
        let home = fixture.home.to_str().unwrap();
        assert_eq!(
            codex_continuation_identity(
                host_platform(),
                &base_env,
                home,
                Some(&options),
                Some(&import_text),
            )
            .as_deref(),
            Some(expected.as_str())
        );

        let preparation = codex_continuation_preparation_input(
            host_platform(),
            &base_env,
            home,
            Some(&options),
            Some(&expected),
            Some(&import_text),
        )
        .unwrap();
        assert_eq!(
            preparation.codex_import_home.as_deref(),
            Some(import_text.as_str())
        );
        assert_eq!(
            preparation
                .expected_shared_continuation_generation
                .as_deref(),
            Some(SHARED_GENERATION)
        );
        assert!(!preparation.allow_legacy_shared_continuation_migration);

        let normal_identity = format!(
            "codex:shared-v2:{SHARED_GENERATION}:{}",
            resolve_codex_path_identity(host_platform(), &source_text)
        );
        let error = codex_continuation_preparation_input(
            host_platform(),
            &base_env,
            home,
            Some(&options),
            Some(&normal_identity),
            Some(&import_text),
        )
        .unwrap_err();
        assert_eq!(
            error,
            "Synara's Codex import storage changed. Restore it before resuming."
        );

        fs::remove_file(import_home.join(CODEX_SHARED_CONTINUATION_MARKER_FILE)).unwrap();
        assert_eq!(
            codex_continuation_identity(
                host_platform(),
                &base_env,
                home,
                Some(&options),
                Some(&import_text),
            ),
            None
        );
    }

    fn overlay_runtime_env(fixture: &Fixture, runtime: &Path) -> Vec<(String, String)> {
        let mut env = fixture.env();
        env.push((
            "SYNARA_HOME".to_string(),
            runtime.to_string_lossy().into_owned(),
        ));
        env
    }

    fn codex_overlay_request<'a>(
        fixture: &'a Fixture,
        env: &'a [(String, String)],
        home_path: Option<&'a str>,
        shadow_home_path: Option<&'a str>,
        account_id: Option<&'a str>,
        append_config_toml: Option<&'a str>,
    ) -> CodexOverlayRequest<'a> {
        CodexOverlayRequest {
            platform: host_platform(),
            env,
            home_dir: fixture.home.to_str().unwrap(),
            home_path,
            shadow_home_path,
            account_id,
            append_config_toml,
            codex_import_home: None,
            expected_shared_continuation_generation: None,
            allow_legacy_shared_continuation_migration: false,
            explicit_codex_home: false,
            explicit_codex_sqlite_home: false,
        }
    }

    fn write_codex_shared_source_entries(source: &Path) {
        fs::create_dir_all(source.join("sessions")).unwrap();
        fs::create_dir_all(source.join("archived_sessions")).unwrap();
        fs::write(source.join("history.jsonl"), "").unwrap();
        fs::write(source.join("session_index.jsonl"), "").unwrap();
    }

    #[test]
    fn codex_overlay_materializes_exact_file_set_and_reuses_private_config() {
        let fixture = Fixture::new("codex-overlay-materialize");
        let source = fixture.root.join("source-home");
        fs::create_dir_all(source.join("prompts")).unwrap();
        write_codex_shared_source_entries(&source);
        fs::write(source.join("auth.json"), codex_auth_json("acct-default")).unwrap();
        fs::write(source.join("models_cache.json"), "{\"models\":[]}").unwrap();
        fs::write(source.join("state.sqlite"), "database").unwrap();
        let source_config = [
            "profile = \"work\"",
            "",
            "[profiles.work]",
            "model = \"gpt-5.6-sol\"",
            "",
            "[projects.\"/repo\"]",
            "trust_level = \"trusted\"",
            "",
        ]
        .join("\n");
        fs::write(source.join("config.toml"), &source_config).unwrap();
        let runtime = fixture.root.join("runtime");
        let env = overlay_runtime_env(&fixture, &runtime);
        let source_text = source.to_string_lossy().into_owned();
        let request = codex_overlay_request(&fixture, &env, Some(&source_text), None, None, None);

        let first = prepare_codex_home_overlay(&request).unwrap();
        let overlay = runtime.join("codex-home-overlay");
        assert_eq!(first.source_home, source_text);
        assert_eq!(
            first.overlay_home.as_deref(),
            Some(overlay.to_string_lossy().as_ref())
        );
        let generation = first.generation.clone().unwrap();
        assert!(shared_continuation_generation_is_valid(&generation));

        let marker: Value = serde_json::from_slice(
            &fs::read(source.join(CODEX_SHARED_CONTINUATION_MARKER_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(marker["version"], json!(2));
        assert_eq!(marker["generation"], json!(generation));
        assert_eq!(
            marker["sourceHomeIdentity"],
            json!(resolve_codex_path_identity(host_platform(), &source_text))
        );
        let lock_path = source.join(SYNARA_SHARED_CONTINUATION_LOCK_DIRECTORY);
        assert!(fs::symlink_metadata(&lock_path).is_err());

        for entry in ["sessions", "archived_sessions", "history.jsonl", "session_index.jsonl", "auth.json", "prompts"] {
            let target = overlay.join(entry);
            let metadata = fs::symlink_metadata(&target).unwrap();
            assert!(metadata.file_type().is_symlink(), "{entry} should be linked");
            assert_eq!(fs::read_link(&target).unwrap(), source.join(entry));
        }
        for excluded in [
            "state.sqlite",
            CODEX_SHARED_CONTINUATION_MARKER_FILE,
            CODEX_LEGACY_SHARED_CONTINUATION_MARKER_FILE,
            SYNARA_SHARED_CONTINUATION_LOCK_DIRECTORY,
        ] {
            assert!(
                fs::symlink_metadata(overlay.join(excluded)).is_err(),
                "{excluded} should not be mirrored into the overlay"
            );
        }
        assert_eq!(
            fs::read_to_string(overlay.join("auth.json")).unwrap(),
            codex_auth_json("acct-default")
        );

        let overlay_config_path = overlay.join("config.toml");
        let overlay_config = fs::read_to_string(&overlay_config_path).unwrap();
        assert!(overlay_config.contains("trust_level = \"trusted\""));
        assert!(overlay_config.contains("[profiles.work]\nmodel = \"gpt-5.6-sol\""));
        assert!(!overlay_config.contains(SYNARA_MANAGED_CODEX_CONFIG_BEGIN));
        assert!(overlay_config.contains(
            "[plugins.\"browser@openai-bundled\"]\nenabled = false"
        ));
        assert_eq!(
            fs::read_to_string(source.join("config.toml")).unwrap(),
            source_config
        );
        let suppressions: Value = serde_json::from_str(
            &fs::read_to_string(overlay.join(SYNARA_CONFIG_SUPPRESSIONS_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(suppressions["version"], json!(1));
        assert!(
            suppressions["sectionHeaders"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "[plugins.\"browser@openai-bundled\"]")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                fs::metadata(&overlay_config_path).unwrap().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(source.join(CODEX_SHARED_CONTINUATION_MARKER_FILE))
                    .unwrap()
                    .mode()
                    & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(overlay.join(SYNARA_CONFIG_SUPPRESSIONS_FILE))
                    .unwrap()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        let before = fs::symlink_metadata(&overlay_config_path).unwrap();
        let second = prepare_codex_home_overlay(&request).unwrap();
        assert_eq!(second.overlay_home, first.overlay_home);
        assert_eq!(second.generation.as_deref(), Some(generation.as_str()));
        assert_eq!(marker["generation"], json!(generation));
        let after = fs::symlink_metadata(&overlay_config_path).unwrap();
        assert!(prepared_metadata_matches(&before, &after));
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(before.ino(), after.ino());
            assert_eq!(before.mtime(), after.mtime());
            assert_eq!(before.mtime_nsec(), after.mtime_nsec());
        }
        let temporary_leftovers: Vec<String> = fs::read_dir(&overlay)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(temporary_leftovers.is_empty());
    }

    #[test]
    fn codex_overlay_shadow_home_and_account_private_state_rules() {
        let fixture = Fixture::new("codex-overlay-shadow");
        let source = fixture.root.join("source-home");
        fs::create_dir_all(&source).unwrap();
        write_codex_shared_source_entries(&source);
        fs::write(source.join("config.toml"), "").unwrap();
        fs::write(source.join("auth.json"), codex_auth_json("acct-default")).unwrap();
        fs::write(source.join("models_cache.json"), "{\"models\":[]}").unwrap();
        let shadow = fixture.root.join("shadow-work");
        fs::create_dir_all(&shadow).unwrap();
        fs::write(shadow.join("auth.json"), codex_auth_json("acct-work")).unwrap();
        fs::write(shadow.join("models_cache.json"), "{\"models\":[\"work\"]}").unwrap();
        let runtime = fixture.root.join("runtime");
        let env = overlay_runtime_env(&fixture, &runtime);
        let source_text = source.to_string_lossy().into_owned();
        let shadow_text = shadow.to_string_lossy().into_owned();
        let request = codex_overlay_request(
            &fixture,
            &env,
            Some(&source_text),
            Some(&shadow_text),
            Some("work"),
            None,
        );
        let prepared = prepare_codex_home_overlay(&request).unwrap();
        let segment =
            codex_overlay_account_segment("work", &source_text, Some(&shadow_text)).unwrap();
        let overlay = runtime
            .join("codex-home-overlay")
            .join("accounts")
            .join(&segment);
        assert_eq!(
            prepared.overlay_home.as_deref(),
            Some(overlay.to_string_lossy().as_ref())
        );
        for entry in ["auth.json", "models_cache.json"] {
            let target = overlay.join(entry);
            let metadata = fs::symlink_metadata(&target).unwrap();
            assert!(metadata.file_type().is_symlink());
            assert_eq!(fs::read_link(&target).unwrap(), shadow.join(entry));
        }
        assert_eq!(
            fs::read_to_string(source.join("auth.json")).unwrap(),
            codex_auth_json("acct-default")
        );
        assert!(fs::symlink_metadata(overlay.join("sessions")).unwrap().file_type().is_symlink());

        let empty_shadow = fixture.root.join("shadow-empty");
        fs::create_dir_all(&empty_shadow).unwrap();
        let empty_text = empty_shadow.to_string_lossy().into_owned();
        let empty_request = codex_overlay_request(
            &fixture,
            &env,
            Some(&source_text),
            Some(&empty_text),
            Some("empty"),
            None,
        );
        let empty_prepared = prepare_codex_home_overlay(&empty_request).unwrap();
        let empty_segment =
            codex_overlay_account_segment("empty", &source_text, Some(&empty_text)).unwrap();
        let empty_overlay = runtime
            .join("codex-home-overlay")
            .join("accounts")
            .join(empty_segment);
        assert_eq!(
            empty_prepared.overlay_home.as_deref(),
            Some(empty_overlay.to_string_lossy().as_ref())
        );
        assert!(fs::symlink_metadata(empty_overlay.join("auth.json")).is_err());
        assert!(fs::symlink_metadata(empty_overlay.join("models_cache.json")).is_err());

        let bad_shadow = fixture.root.join("shadow-symlink-auth");
        fs::create_dir_all(&bad_shadow).unwrap();
        symlink_file(&source.join("auth.json"), &bad_shadow.join("auth.json"));
        let bad_text = bad_shadow.to_string_lossy().into_owned();
        let bad_request = codex_overlay_request(
            &fixture,
            &env,
            Some(&source_text),
            Some(&bad_text),
            Some("bad"),
            None,
        );
        let error = prepare_codex_home_overlay(&bad_request).unwrap_err();
        assert!(error.contains("is a symlink"), "unexpected error: {error}");

        let same_request = codex_overlay_request(
            &fixture,
            &env,
            Some(&source_text),
            Some(&source_text),
            Some("same"),
            None,
        );
        let error = prepare_codex_home_overlay(&same_request).unwrap_err();
        assert!(error.contains("different from CODEX_HOME"), "unexpected error: {error}");

        let shadow_link = fixture.root.join("shadow-dir-link");
        symlink_directory(&source, &shadow_link);
        let link_text = shadow_link.to_string_lossy().into_owned();
        let link_request = codex_overlay_request(
            &fixture,
            &env,
            Some(&source_text),
            Some(&link_text),
            Some("link"),
            None,
        );
        let error = prepare_codex_home_overlay(&link_request).unwrap_err();
        assert!(error.contains("shadow home"), "unexpected error: {error}");

        let aliased_parent = fixture.root.join("aliased-parent");
        symlink_directory(&fixture.root, &aliased_parent);
        let aliased_shadow = aliased_parent
            .join(source.file_name().unwrap())
            .to_string_lossy()
            .into_owned();
        let alias_request = codex_overlay_request(
            &fixture,
            &env,
            Some(&source_text),
            Some(&aliased_shadow),
            Some("alias"),
            None,
        );
        let error = prepare_codex_home_overlay(&alias_request).unwrap_err();
        assert!(error.contains("different from CODEX_HOME"), "unexpected error: {error}");
    }

    #[test]
    fn codex_overlay_keeps_shared_private_state_out_of_account_overlays() {
        let fixture = Fixture::new("codex-overlay-account-private");
        let source = fixture.root.join("source-home");
        fs::create_dir_all(&source).unwrap();
        write_codex_shared_source_entries(&source);
        fs::write(source.join("config.toml"), "").unwrap();
        fs::write(source.join("auth.json"), codex_auth_json("acct-shared")).unwrap();
        fs::write(source.join("models_cache.json"), "{\"models\":[]}").unwrap();
        let runtime = fixture.root.join("runtime");
        let mut env = fixture.env();
        env.push((
            "CODEX_HOME".to_string(),
            source.to_string_lossy().into_owned(),
        ));
        env.push((
            "SYNARA_HOME".to_string(),
            runtime.to_string_lossy().into_owned(),
        ));
        let request = codex_overlay_request(&fixture, &env, None, None, Some("work"), None);
        let prepared = prepare_codex_home_overlay(&request).unwrap();
        let segment =
            codex_overlay_account_segment("work", &source.to_string_lossy(), None).unwrap();
        let overlay = runtime
            .join("codex-home-overlay")
            .join("accounts")
            .join(&segment);
        assert_eq!(
            prepared.overlay_home.as_deref(),
            Some(overlay.to_string_lossy().as_ref())
        );
        for entry in ["auth.json", "models_cache.json"] {
            assert!(
                fs::symlink_metadata(overlay.join(entry)).is_err(),
                "shared private state leaked into account overlay"
            );
        }
        assert!(fs::symlink_metadata(overlay.join("sessions")).unwrap().file_type().is_symlink());

        for entry in ["auth.json", "models_cache.json"] {
            symlink_file(&source.join(entry), &overlay.join(entry));
        }
        prepare_codex_home_overlay(&request).unwrap();
        for entry in ["auth.json", "models_cache.json"] {
            assert!(fs::symlink_metadata(overlay.join(entry)).is_err());
        }
        fs::write(overlay.join("auth.json"), codex_auth_json("acct-work")).unwrap();
        fs::write(overlay.join("models_cache.json"), "{\"models\":[\"work\"]}").unwrap();
        prepare_codex_home_overlay(&request).unwrap();
        for entry in ["auth.json", "models_cache.json"] {
            assert!(fs::symlink_metadata(overlay.join(entry)).unwrap().is_file());
        }

        let dedicated = fixture.root.join("dedicated-home");
        fs::create_dir_all(&dedicated).unwrap();
        write_codex_shared_source_entries(&dedicated);
        fs::write(dedicated.join("config.toml"), "").unwrap();
        fs::write(dedicated.join("auth.json"), codex_auth_json("acct-dedicated")).unwrap();
        fs::write(dedicated.join("models_cache.json"), "{\"models\":[]}").unwrap();
        let dedicated_text = dedicated.to_string_lossy().into_owned();
        let dedicated_env = fixture.env();
        let dedicated_request = codex_overlay_request(
            &fixture,
            &dedicated_env,
            Some(&dedicated_text),
            None,
            Some("work"),
            None,
        );
        let dedicated_prepared =
            prepare_codex_home_overlay(&dedicated_request).unwrap();
        let dedicated_segment =
            codex_overlay_account_segment("work", &dedicated_text, None).unwrap();
        let dedicated_overlay = Path::new(dedicated_prepared.overlay_home.as_deref().unwrap());
        assert!(dedicated_overlay.ends_with(
            Path::new(SYNARA_CODEX_HOME_OVERLAY_DIR)
                .join(SYNARA_CODEX_HOME_ACCOUNT_OVERLAYS_DIR)
                .join(dedicated_segment)
        ));
        for entry in ["auth.json", "models_cache.json"] {
            let target = dedicated_overlay.join(entry);
            let metadata = fs::symlink_metadata(&target).unwrap();
            assert!(metadata.file_type().is_symlink());
            assert_eq!(fs::read_link(&target).unwrap(), dedicated.join(entry));
        }
    }

    #[test]
    fn codex_overlay_creates_and_pins_shared_continuation_generation() {
        let fixture = Fixture::new("codex-overlay-generation");
        let source = fixture.root.join("source-home");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("config.toml"), "").unwrap();
        let runtime = fixture.root.join("runtime");
        let env = overlay_runtime_env(&fixture, &runtime);
        let source_text = source.to_string_lossy().into_owned();
        let request = codex_overlay_request(&fixture, &env, Some(&source_text), None, None, None);
        let prepared = prepare_codex_home_overlay(&request).unwrap();
        let generation = prepared.generation.clone().unwrap();
        assert!(shared_continuation_generation_is_valid(&generation));
        assert!(source.join("sessions").is_dir());
        assert!(source.join("archived_sessions").is_dir());
        assert!(source.join("history.jsonl").is_file());
        assert!(source.join("session_index.jsonl").is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                fs::metadata(source.join("history.jsonl")).unwrap().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(
            shared_continuation_generation(
                &fixture,
                &env,
                Some(&source_text),
                None,
                None,
                None
            )
            .as_deref(),
            Some(generation.as_str())
        );

        let mut expected_request = request.clone();
        expected_request.expected_shared_continuation_generation = Some(&generation);
        let verified =
            prepare_codex_home_overlay_from_prepared_continuation_source(&expected_request)
                .unwrap();
        assert_eq!(verified.generation.as_deref(), Some(generation.as_str()));

        let marker_path = source.join(CODEX_SHARED_CONTINUATION_MARKER_FILE);
        let marker_before = fs::read(&marker_path).unwrap();
        prepare_codex_home_overlay(&request).unwrap();
        assert_eq!(fs::read(&marker_path).unwrap(), marker_before);

        let wrong_generation = "123e4567-e89b-42d3-a456-426614174000";
        let mut wrong_request = request.clone();
        wrong_request.expected_shared_continuation_generation = Some(wrong_generation);
        let error =
            prepare_codex_home_overlay_from_prepared_continuation_source(&wrong_request)
                .unwrap_err();
        assert!(
            error.contains("has generation") && error.contains("expected"),
            "unexpected error: {error}"
        );

        fs::remove_dir_all(source.join("sessions")).unwrap();
        let error = prepare_codex_home_overlay(&request).unwrap_err();
        assert!(
            error.contains("missing 'sessions'") && error.contains("refusing to recreate"),
            "unexpected error: {error}"
        );
        assert!(!source.join("sessions").exists());
        assert!(fs::symlink_metadata(&source.join(SYNARA_SHARED_CONTINUATION_LOCK_DIRECTORY)).is_err());

        let fresh = fixture.root.join("fresh-source");
        fs::create_dir_all(&fresh).unwrap();
        fs::write(fresh.join("config.toml"), "").unwrap();
        let fresh_text = fresh.to_string_lossy().into_owned();
        let fresh_runtime = fixture.root.join("fresh-runtime");
        let fresh_env = overlay_runtime_env(&fixture, &fresh_runtime);
        let fresh_request =
            codex_overlay_request(&fixture, &fresh_env, Some(&fresh_text), None, None, None);
        let error =
            prepare_codex_home_overlay_from_prepared_continuation_source(&fresh_request)
                .unwrap_err();
        assert!(error.contains("missing or damaged"), "unexpected error: {error}");
        assert!(!fresh.join("sessions").exists());

        let legacy = fixture.root.join("legacy-source");
        fs::create_dir_all(&legacy).unwrap();
        write_codex_shared_source_entries(&legacy);
        fs::write(legacy.join("config.toml"), "").unwrap();
        let legacy_text = legacy.to_string_lossy().into_owned();
        let legacy_runtime = fixture.root.join("legacy-runtime");
        let legacy_env = overlay_runtime_env(&fixture, &legacy_runtime);
        fs::write(
            legacy.join(CODEX_LEGACY_SHARED_CONTINUATION_MARKER_FILE),
            json!({
                "version": 1,
                "sourceHomeIdentity": resolve_codex_path_identity(host_platform(), &legacy_text),
            })
            .to_string(),
        )
        .unwrap();
        let legacy_request =
            codex_overlay_request(&fixture, &legacy_env, Some(&legacy_text), None, None, None);
        let error =
            prepare_codex_home_overlay_from_prepared_continuation_source(&legacy_request)
                .unwrap_err();
        assert!(
            error.contains("legacy marker"),
            "unexpected error: {error}"
        );
        let mut migrate_request = legacy_request.clone();
        migrate_request.allow_legacy_shared_continuation_migration = true;
        let migrated =
            prepare_codex_home_overlay_from_prepared_continuation_source(&migrate_request)
                .unwrap();
        assert!(migrated.generation.is_some());
        let marker: Value = serde_json::from_slice(
            &fs::read(legacy.join(CODEX_SHARED_CONTINUATION_MARKER_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(marker["migratedFromVersion"], json!(1));
        assert!(
            fs::symlink_metadata(legacy.join(CODEX_LEGACY_SHARED_CONTINUATION_MARKER_FILE))
                .is_err()
        );
    }

    #[test]
    fn codex_overlay_cleans_legacy_database_links_and_fails_closed_on_conflicts() {
        let fixture = Fixture::new("codex-overlay-conflicts");
        let source = fixture.root.join("source-home");
        fs::create_dir_all(&source).unwrap();
        write_codex_shared_source_entries(&source);
        let source_text = source.to_string_lossy().into_owned();
        fs::write(
            source.join("config.toml"),
            "sqlite_home = \"/tmp/other-codex\"\n",
        )
        .unwrap();
        let runtime = fixture.root.join("runtime");
        let env = overlay_runtime_env(&fixture, &runtime);
        let request = codex_overlay_request(&fixture, &env, Some(&source_text), None, None, None);
        let error = prepare_codex_home_overlay(&request).unwrap_err();
        assert!(
            error.contains("sqlite_home") && error.contains("source CODEX_HOME"),
            "unexpected error: {error}"
        );
        assert!(fs::symlink_metadata(runtime.join("codex-home-overlay")).is_err());

        fs::write(source.join("config.toml"), "sqlite_home = \"relative/path\"\n").unwrap();
        let error = prepare_codex_home_overlay(&request).unwrap_err();
        assert!(error.contains("sqlite_home"), "unexpected error: {error}");

        fs::write(
            source.join("config.toml"),
            "profile = \"work\"\n\n[profiles.work]\nsqlite_home = \"/tmp/ignored\"\n",
        )
        .unwrap();
        let prepared = prepare_codex_home_overlay(&request).unwrap();
        let overlay = Path::new(prepared.overlay_home.as_deref().unwrap());
        fs::write(source.join("state.sqlite"), "source-db").unwrap();
        symlink_file(&source.join("state.sqlite"), &overlay.join("state.sqlite-wal"));
        fs::write(overlay.join("state.sqlite"), "real-overlay-db").unwrap();
        prepare_codex_home_overlay(&request).unwrap();
        assert!(fs::symlink_metadata(overlay.join("state.sqlite-wal")).is_err());
        assert_eq!(
            fs::read_to_string(overlay.join("state.sqlite")).unwrap(),
            "real-overlay-db"
        );
        assert_eq!(
            fs::read_to_string(source.join("state.sqlite")).unwrap(),
            "source-db"
        );

        let legacy_source = fixture.root.join("legacy-overlay-source");
        fs::create_dir_all(&legacy_source).unwrap();
        fs::write(legacy_source.join("config.toml"), "").unwrap();
        let legacy_text = legacy_source.to_string_lossy().into_owned();
        let legacy_runtime = fixture.root.join("legacy-runtime");
        let legacy_env = overlay_runtime_env(&fixture, &legacy_runtime);
        let legacy_overlay = legacy_runtime.join("codex-home-overlay");
        fs::create_dir_all(legacy_overlay.join("sessions")).unwrap();
        fs::write(legacy_overlay.join("sessions/legacy.jsonl"), "legacy").unwrap();
        let legacy_request =
            codex_overlay_request(&fixture, &legacy_env, Some(&legacy_text), None, None, None);
        let error = prepare_codex_home_overlay(&legacy_request).unwrap_err();
        assert!(
            error.contains("refusing to migrate legacy state automatically"),
            "unexpected error: {error}"
        );
        assert!(!legacy_source.join("sessions").exists());
        assert_eq!(
            fs::read_to_string(legacy_overlay.join("sessions/legacy.jsonl")).unwrap(),
            "legacy"
        );

        let both_source = fixture.root.join("both-source");
        fs::create_dir_all(&both_source).unwrap();
        fs::write(both_source.join("config.toml"), "").unwrap();
        fs::create_dir_all(both_source.join("sessions")).unwrap();
        let both_text = both_source.to_string_lossy().into_owned();
        let both_runtime = fixture.root.join("both-runtime");
        let both_env = overlay_runtime_env(&fixture, &both_runtime);
        fs::create_dir_all(both_runtime.join("codex-home-overlay").join("sessions")).unwrap();
        let both_request =
            codex_overlay_request(&fixture, &both_env, Some(&both_text), None, None, None);
        let error = prepare_codex_home_overlay(&both_request).unwrap_err();
        assert!(
            error.contains("exists as real entries in both"),
            "unexpected error: {error}"
        );

        let stale_source = fixture.root.join("stale-source");
        fs::create_dir_all(&stale_source).unwrap();
        write_codex_shared_source_entries(&stale_source);
        fs::write(stale_source.join("config.toml"), "").unwrap();
        let stale_text = stale_source.to_string_lossy().into_owned();
        let stale_runtime = fixture.root.join("stale-runtime");
        let stale_env = overlay_runtime_env(&fixture, &stale_runtime);
        let other_archive = fixture.root.join("other-archive");
        fs::create_dir_all(&other_archive).unwrap();
        let stale_overlay = stale_runtime.join("codex-home-overlay");
        fs::create_dir_all(&stale_overlay).unwrap();
        symlink_directory(&other_archive, &stale_overlay.join("archived_sessions"));
        let stale_request =
            codex_overlay_request(&fixture, &stale_env, Some(&stale_text), None, None, None);
        let error = prepare_codex_home_overlay(&stale_request).unwrap_err();
        assert!(
            error.contains("points outside the shared source home"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn codex_overlay_rewrites_managed_config_and_preserves_project_trust() {
        let fixture = Fixture::new("codex-overlay-managed-config");
        let source = fixture.root.join("source-home");
        fs::create_dir_all(&source).unwrap();
        write_codex_shared_source_entries(&source);
        let source_config = [
            "profile = \"work\"",
            "notes = \"wrap overlays with # >>> synara managed config >>> and # <<< synara managed config <<< markers\"",
            "guide = \"\"\"",
            "# >>> synara managed config >>>",
            "keep this indented text intact",
            "# <<< synara managed config <<<",
            "\"\"\"",
            "",
            "# >>> synara managed config >>>",
            "[mcp_servers.synara]",
            "url = \"http://127.0.0.1:61240/mcp\"",
            "bearer_token_env_var = \"SYNARA_AGENT_GATEWAY_TOKEN\"",
            "",
            "[mcp_servers.synara.headers]",
            "Authorization = \"stale-inline-secret\"",
            "# <<< synara managed config <<<",
            "",
            "[mcp_servers.user-tool]",
            "url = \"http://127.0.0.1:2222/user-tool\"",
            "",
            "[profiles.work]",
            "model = \"gpt-5.6-sol\"",
            "",
            "[projects.\"/repo\"]",
            "trust_level = \"trusted\"",
            "",
            "[shell_environment_policy]",
            "inherit = \"core\"",
            "exclude = [\"USER_SECRET\"]",
            "",
            "[plugins.\"browser@openai-bundled\"]",
            "enabled = true",
            "",
        ]
        .join("\n");
        fs::write(source.join("config.toml"), &source_config).unwrap();
        let runtime = fixture.root.join("runtime");
        let env = overlay_runtime_env(&fixture, &runtime);
        let source_text = source.to_string_lossy().into_owned();
        let managed = [
            "[mcp_servers.synara]",
            "url = \"http://127.0.0.1:64449/mcp\"",
            "bearer_token_env_var = \"SYNARA_AGENT_GATEWAY_TOKEN\"",
            "",
            "[shell_environment_policy]",
            "exclude = [\"SYNARA_AGENT_GATEWAY_TOKEN\"]",
        ]
        .join("\n");
        let request = codex_overlay_request(
            &fixture,
            &env,
            Some(&source_text),
            None,
            None,
            Some(&managed),
        );
        let prepared = prepare_codex_home_overlay(&request).unwrap();
        let overlay = Path::new(prepared.overlay_home.as_deref().unwrap());
        let overlay_config = fs::read_to_string(overlay.join("config.toml")).unwrap();
        assert!(overlay_config.contains(
            "notes = \"wrap overlays with # >>> synara managed config >>> and # <<< synara managed config <<< markers\""
        ));
        assert!(overlay_config.contains("keep this indented text intact"));
        assert!(overlay_config.contains("url = \"http://127.0.0.1:64449/mcp\""));
        assert!(!overlay_config.contains("http://127.0.0.1:61240/mcp"));
        assert!(!overlay_config.contains("stale-inline-secret"));
        assert!(!overlay_config.contains("[mcp_servers.synara.headers]"));
        assert_eq!(
            overlay_config
                .lines()
                .filter(|line| *line == "[mcp_servers.synara]")
                .count(),
            1
        );
        assert_eq!(
            overlay_config
                .lines()
                .filter(|line| *line == SYNARA_MANAGED_CODEX_CONFIG_BEGIN)
                .count(),
            2
        );
        assert!(overlay_config.contains("trust_level = \"trusted\""));
        assert!(overlay_config.contains("[profiles.work]\nmodel = \"gpt-5.6-sol\""));
        assert!(overlay_config.contains(
            "[mcp_servers.user-tool]\nurl = \"http://127.0.0.1:2222/user-tool\""
        ));
        assert!(overlay_config.contains("exclude = [\"SYNARA_AGENT_GATEWAY_TOKEN\", \"USER_SECRET\"]"));
        assert!(overlay_config.contains(
            "[plugins.\"browser@openai-bundled\"]\nenabled = false"
        ));
        assert_eq!(
            fs::read_to_string(source.join("config.toml")).unwrap(),
            source_config
        );

        let no_append_request =
            codex_overlay_request(&fixture, &env, Some(&source_text), None, None, None);
        prepare_codex_home_overlay(&no_append_request).unwrap();
        assert_eq!(
            fs::read_to_string(overlay.join("config.toml")).unwrap(),
            overlay_config
        );

        let disabled = disable_codex_config_sections(
            "[ plugins . \"computer-use@openai-bundled\" ]\nenabled = true\n\n[plugins.other]\nenabled = true",
            &["[plugins.\"computer-use@openai-bundled\"]".to_string()],
            true,
        )
        .unwrap();
        assert_eq!(
            disabled,
            "[ plugins . \"computer-use@openai-bundled\" ]\nenabled = false\n\n[plugins.other]\nenabled = true"
        );
        let escaped = disable_codex_config_sections(
            "[plugins.\"computer-use\\u0040openai-bundled\"]\nenabled = true",
            &["[plugins.\"computer-use@openai-bundled\"]".to_string()],
            true,
        )
        .unwrap();
        assert_eq!(
            escaped,
            "[plugins.\"computer-use\\u0040openai-bundled\"]\nenabled = false"
        );
    }

    #[test]
    fn codex_overlay_config_publish_replaces_links_and_preserves_private_files() {
        let fixture = Fixture::new("codex-overlay-atomic-config");
        let directory = fixture.root.join("overlay");
        fs::create_dir_all(&directory).unwrap();
        let target = directory.join("config.toml");
        let contents = "model = \"same\"\n";
        write_codex_overlay_config_atomically(&target, contents).unwrap();
        let before = fs::symlink_metadata(&target).unwrap();
        write_codex_overlay_config_atomically(&target, contents).unwrap();
        let after = fs::symlink_metadata(&target).unwrap();
        assert!(prepared_metadata_matches(&before, &after));
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(before.ino(), after.ino());
            assert_eq!(before.mtime(), after.mtime());
            assert_eq!(before.mtime_nsec(), after.mtime_nsec());
            assert_eq!(after.mode() & 0o777, 0o600);
        }

        let source = fixture.root.join("source.toml");
        fs::write(&source, contents).unwrap();
        fs::remove_file(&target).unwrap();
        symlink_file(&source, &target);
        write_codex_overlay_config_atomically(&target, contents).unwrap();
        let replaced = fs::symlink_metadata(&target).unwrap();
        assert!(!replaced.file_type().is_symlink());
        assert!(replaced.is_file());
        assert_eq!(fs::read_to_string(&target).unwrap(), contents);
        assert_eq!(fs::read_to_string(&source).unwrap(), contents);

        fs::remove_file(&target).unwrap();
        fs::hard_link(&source, &target).unwrap();
        write_codex_overlay_config_atomically(&target, contents).unwrap();
        let replaced = fs::symlink_metadata(&target).unwrap();
        assert!(replaced.is_file());
        assert_eq!(fs::read_to_string(&target).unwrap(), contents);
        assert_eq!(fs::read_to_string(&source).unwrap(), contents);

        write_codex_overlay_config_atomically(&target, "model = \"changed\"\n").unwrap();
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "model = \"changed\"\n"
        );

        let auth_source = fixture.root.join("auth.json");
        fs::write(&auth_source, "{\"account\":\"new\"}").unwrap();
        let auth_target = directory.join("auth.json");
        fs::write(&auth_target, "{\"account\":\"old\"}").unwrap();
        link_or_copy_codex_overlay_entry("auth.json", &auth_source, &auth_target, false).unwrap();
        assert_eq!(
            fs::read_to_string(&auth_target).unwrap(),
            "{\"account\":\"new\"}"
        );

        let sessions_source = fixture.root.join("sessions");
        fs::create_dir_all(&sessions_source).unwrap();
        let sessions_target = directory.join("sessions");
        fs::create_dir_all(&sessions_target).unwrap();
        let error =
            link_or_copy_codex_overlay_entry("sessions", &sessions_source, &sessions_target, true)
                .unwrap_err();
        assert!(error.contains("could not link Codex overlay entry sessions"));
    }

    #[test]
    fn codex_overlay_process_env_scopes_home_and_sqlite_home() {
        let fixture = Fixture::new("codex-overlay-env");
        let source = fixture.root.join("source-home");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("config.toml"), "").unwrap();
        let runtime = fixture.root.join("runtime");
        let mut env = overlay_runtime_env(&fixture, &runtime);
        env.push(("OPENAI_API_KEY".to_string(), "ambient-key".to_string()));
        env.push(("NODE_OPTIONS".to_string(), "--inspect".to_string()));
        let source_text = source.to_string_lossy().into_owned();
        let request = codex_overlay_request(&fixture, &env, Some(&source_text), None, None, None);
        let effective = build_codex_process_env_with_overlay(&request, false).unwrap();
        let platform = host_platform();
        let expected_overlay = runtime.join("codex-home-overlay");
        assert_eq!(
            env_get(platform, &effective, "CODEX_HOME"),
            Some(expected_overlay.to_string_lossy().as_ref())
        );
        assert_eq!(
            env_get(platform, &effective, "CODEX_SQLITE_HOME"),
            Some(resolved_native_path(platform, &source_text).as_str())
        );
        assert_eq!(env_get(platform, &effective, "SYNARA_HOME"), None);
        assert_eq!(env_get(platform, &effective, "NODE_OPTIONS"), None);
        assert_eq!(
            env_get(platform, &effective, "OPENAI_API_KEY"),
            Some("ambient-key")
        );

        let skipped_runtime = fixture.root.join("skip-runtime");
        let skipped_env = overlay_runtime_env(&fixture, &skipped_runtime);
        let skipped_request =
            codex_overlay_request(&fixture, &skipped_env, Some(&source_text), None, None, None);
        let skipped = build_codex_process_env_with_overlay(&skipped_request, true).unwrap();
        assert!(fs::symlink_metadata(skipped_runtime.join("codex-home-overlay")).is_err());
        assert_eq!(
            env_get(platform, &skipped, "CODEX_HOME"),
            Some(source_text.as_str())
        );
        assert_eq!(
            env_get(platform, &skipped, "CODEX_SQLITE_HOME"),
            Some(resolved_native_path(platform, &source_text).as_str())
        );
    }
}
