//! Pi OpenCode model catalog, ported from upstream `piOpenCodeCatalog.ts`.
//!
//! Upstream registers the validated catalog into the in-process SDK runtime.
//! The Rust backend drives the official `pi` CLI as a subprocess instead, so
//! the same outcome is reached through the SDK's native composition points:
//! `<agentDir>/models-store.json` persists the refreshed catalog exactly like
//! Pi 1.4.0 `FileModelsStore` (the CLI restores that provider overlay on
//! start), and `<agentDir>/models.json` carries the same entries over its
//! built-in provider base. User-defined `models.json` entries always win
//! collisions, matching upstream's "user registrations still win" ordering.
//!
//! Everything fetched is public metadata: credentials are never replayed to
//! catalog endpoints — `auth.json` credentials are inspected only for the
//! upstream Pi 1.4.0 configured-auth decision (credential type, key
//! resolvability including executing an `api_key` `!command` the way
//! `AuthStorage.read` does through `resolveConfigValue`, and the OAuth
//! expiry/refresh lifecycle for the Radius OAuth overlay), never logging or
//! exposing a usable secret, and `models.json` provider `apiKey` references
//! are resolved only to the same boolean gate.

use crate::acp_runner::err;
use crate::process_command::{
    CliCommandError, CliCommandOptions, CliOutputMode, run_command_capture_with_timeout,
};
use crate::todo::WsErr;
use serde_json::{Value, json};
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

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
            "https://opencode.ai/inference/v1",
            "https://opencode.ai/zen/v1",
        ]),
        "openai-completions" => Some(&[
            "https://opencode.ai/inference/openai/v1",
            "https://opencode.ai/inference/v1",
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

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Blocking HTTP inside an isolated thread: reqwest's blocking client panics
/// when dropped in async context. Same hardening as upstream outboundHttp:
/// 5s timeout, response byte cap, no redirects.
pub(crate) fn fetch_json(url: &str) -> Result<Value, WsErr> {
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

/// Pi 1.4.0 `getFileRevision`: process-local `statSync(..., { bigint: true })`
/// identity `${dev}:${ino}:${size}:${mtimeNs}:${ctimeNs}` for `auth.json`.
/// `AuthStorage` skips a reload while this value is unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
struct AuthFileRevision {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i128,
    ctime_ns: i128,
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
#[repr(C)]
struct WinFileBasicInfo {
    creation_time: i64,
    last_access_time: i64,
    last_write_time: i64,
    change_time: i64,
    file_attributes: u32,
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFileInformationByHandle(
        handle: *mut core::ffi::c_void,
        info: *mut WinByHandleFileInformation,
    ) -> i32;
    fn GetFileInformationByHandleEx(
        handle: *mut core::ffi::c_void,
        info_class: i32,
        info: *mut core::ffi::c_void,
        size: u32,
    ) -> i32;
}

#[cfg(windows)]
fn win_filetime_ns(ticks: i64) -> i128 {
    const WINDOWS_TO_UNIX_EPOCH_100NS: i128 = 116_444_736_000_000_000;
    (ticks as i128 - WINDOWS_TO_UNIX_EPOCH_100NS) * 100
}

#[cfg(windows)]
fn win_path_auth_revision(path: &std::path::Path) -> Option<AuthFileRevision> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    let mut options = std::fs::OpenOptions::new();
    options
        .access_mode(0)
        .share_mode(7)
        .custom_flags(0x0200_0000);
    let file = options.open(path).ok()?;
    let handle = file.as_raw_handle() as *mut core::ffi::c_void;
    let mut handle_info: WinByHandleFileInformation = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(handle, &mut handle_info) } == 0 {
        return None;
    }
    let mut basic_info: WinFileBasicInfo = unsafe { std::mem::zeroed() };
    let basic_ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            // FileBasicInfo
            0,
            &mut basic_info as *mut WinFileBasicInfo as *mut core::ffi::c_void,
            std::mem::size_of::<WinFileBasicInfo>() as u32,
        )
    };
    if basic_ok == 0 {
        return None;
    }
    Some(AuthFileRevision {
        dev: handle_info.volume_serial_number as u64,
        ino: ((handle_info.file_index_high as u64) << 32) | handle_info.file_index_low as u64,
        size: ((handle_info.file_size_high as u64) << 32) | handle_info.file_size_low as u64,
        mtime_ns: win_filetime_ns(basic_info.last_write_time),
        ctime_ns: win_filetime_ns(basic_info.change_time),
    })
}

#[cfg(unix)]
fn auth_file_revision(path: &std::path::Path) -> Option<AuthFileRevision> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).ok()?;
    Some(AuthFileRevision {
        dev: metadata.dev(),
        ino: metadata.ino(),
        size: metadata.len(),
        mtime_ns: metadata.mtime() as i128 * 1_000_000_000 + metadata.mtime_nsec() as i128,
        ctime_ns: metadata.ctime() as i128 * 1_000_000_000 + metadata.ctime_nsec() as i128,
    })
}

#[cfg(windows)]
fn auth_file_revision(path: &std::path::Path) -> Option<AuthFileRevision> {
    win_path_auth_revision(path)
}

#[cfg(not(any(unix, windows)))]
fn auth_file_revision(path: &std::path::Path) -> Option<AuthFileRevision> {
    let _ = path;
    None
}

#[derive(Clone)]
struct AuthFileSnapshot {
    data: Value,
    revision: Option<AuthFileRevision>,
    /// Shared single-flight reload mirroring `AuthStorage.readState.reload`.
    reload: Option<std::sync::Arc<AuthReload>>,
}

/// Shared in-flight reload for one `auth.json` path. Upstream coalesces
/// overlapping `readLatestData` callers onto one `reload` promise and clears
/// the slot only when the promise still matches it.
struct AuthReload {
    outcome: Mutex<Option<Result<Value, ()>>>,
    ready: std::sync::Condvar,
}

impl AuthReload {
    fn new() -> Self {
        Self {
            outcome: Mutex::new(None),
            ready: std::sync::Condvar::new(),
        }
    }

    fn publish(&self, result: Result<Value, ()>) {
        let mut outcome = self
            .outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *outcome = Some(result);
        self.ready.notify_all();
    }

    fn wait(&self) -> Result<Value, ()> {
        let mut outcome = self
            .outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(result) = outcome.as_ref() {
                return result.clone();
            }
            outcome = self
                .ready
                .wait(outcome)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

/// Pi 1.4.0 `AuthStorage` caches one parsed `auth.json` per path across
/// instances and only reloads when the file revision changes.
static AUTH_FILE_SNAPSHOTS: LazyLock<
    Mutex<std::collections::HashMap<std::path::PathBuf, AuthFileSnapshot>>,
> = LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// `FileAuthStorageBackend.withLock` creates a missing auth file as `{}` before
/// reading. The mode applies only on creation so managed permissions survive.
fn ensure_pi_auth_file_exists(path: &std::path::Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    if path.exists() {
        return Ok(());
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(mut file) => {
            use std::io::Write;
            file.write_all(b"{}")
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

/// Read the file contents the way upstream's `withLockAsync` callback does:
/// `existsSync(path) ? readFileSync(path, "utf-8") : undefined`, where
/// `parseStorageData` treats missing/empty content as `{}`. Node decodes
/// invalid UTF-8 with replacement characters instead of throwing, so the
/// bytes go through the same lossy UTF-8 conversion before parsing.
fn read_auth_file_content(path: &std::path::Path) -> Result<String, ()> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(_) => Err(()),
    }
}

/// Upstream `AuthStorage.parseStorageData`: empty/absent content is `{}`,
/// otherwise a BOM-tolerant JSON parse.
fn parse_auth_file_content(content: &str) -> Result<Value, ()> {
    if content.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(strip_bom(content)).map_err(|_| ())
}

enum AuthReloadRole {
    Waiter(std::sync::Arc<AuthReload>),
    Leader(std::sync::Arc<AuthReload>),
}

/// `AuthStorage.readLatestData` clears `readState.reload` only when it still
/// points to the settling reload, so a stale reload cannot drop a newer flight.
fn clear_auth_reload_if_current(
    entry: &mut AuthFileSnapshot,
    reload: &std::sync::Arc<AuthReload>,
) {
    if entry
        .reload
        .as_ref()
        .is_some_and(|current| std::sync::Arc::ptr_eq(current, reload))
    {
        entry.reload = None;
    }
}

/// Reload one snapshot inside the cross-process `auth.json.lock`, updating the
/// cached data and revision under the same lock before release. Malformed
/// content preserves the last valid data/revision and fails closed.
fn perform_auth_snapshot_reload(
    path: &std::path::Path,
    lock_options: PiAuthLockOptions,
) -> Result<Value, ()> {
    ensure_pi_auth_file_exists(path).map_err(|_| ())?;
    let lock = acquire_pi_auth_lock_with(
        &pi_auth_lock_path(path),
        lock_options,
        std::time::SystemTime::now,
    )?;
    let outcome = (|| -> Result<Value, ()> {
        lock.ensure_not_compromised()?;
        let content = read_auth_file_content(path)?;
        let parsed = parse_auth_file_content(&content)?;
        let loaded_revision = auth_file_revision(path);
        let data = {
            let mut snapshots = AUTH_FILE_SNAPSHOTS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = snapshots
                .entry(path.to_path_buf())
                .or_insert_with(|| AuthFileSnapshot {
                    data: json!({}),
                    revision: None,
                    reload: None,
                });
            entry.data = parsed;
            entry.revision = loaded_revision;
            entry.data.clone()
        };
        lock.ensure_not_compromised()?;
        Ok(data)
    })();
    let _ = lock.release();
    outcome
}

/// Read the cached `AuthStorage` data, reloading on a revision change.
///
/// Like `AuthStorage.readLatestData`, overlapping callers for the same path
/// join one in-flight reload instead of re-entering the cross-process
/// `auth.json.lock` (`FileAuthStorageBackend.withLockAsync`). The reload reads
/// content and stats the revision under the lock, so a concurrent writer
/// cannot leave old bytes stamped with a new revision. A missing or empty file
/// is `{}`; a malformed reload preserves the cached data/revision and reports
/// an error to every joined reader (fail closed, matching `readLatestData`
/// when a signal is supplied, as `Models.checkAuth` always does through
/// `operationSignal`).
fn read_auth_snapshot_with_options(
    path: &std::path::Path,
    lock_options: PiAuthLockOptions,
) -> Result<Value, ()> {
    let role = {
        let mut snapshots = AUTH_FILE_SNAPSHOTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = snapshots.get(path) {
            let revision = auth_file_revision(path);
            if revision.is_some() && revision == entry.revision {
                return Ok(entry.data.clone());
            }
        }
        let existing = snapshots.get(path).and_then(|entry| entry.reload.clone());
        if let Some(reload) = existing {
            AuthReloadRole::Waiter(reload)
        } else {
            let reload = std::sync::Arc::new(AuthReload::new());
            let entry = snapshots
                .entry(path.to_path_buf())
                .or_insert_with(|| AuthFileSnapshot {
                    data: json!({}),
                    revision: None,
                    reload: None,
                });
            entry.reload = Some(reload.clone());
            AuthReloadRole::Leader(reload)
        }
    };
    match role {
        AuthReloadRole::Waiter(reload) => reload.wait(),
        AuthReloadRole::Leader(reload) => {
            let result = perform_auth_snapshot_reload(path, lock_options);
            {
                let mut snapshots = AUTH_FILE_SNAPSHOTS
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(entry) = snapshots.get_mut(path) {
                    clear_auth_reload_if_current(entry, &reload);
                }
            }
            reload.publish(result.clone());
            result
        }
    }
}

pub(crate) enum StoredAuthRead {
    Missing,
    Credential(Value),
    /// The file exists but cannot be read/parsed, or its root is `null`, which
    /// makes `AuthStorage.read` reject (and blocks environment fallback).
    Invalid,
}

fn read_stored_auth_with_options(
    agent_dir: &std::path::Path,
    provider: &str,
    lock_options: PiAuthLockOptions,
) -> StoredAuthRead {
    let path = agent_dir.join("auth.json");
    let data = match read_auth_snapshot_with_options(&path, lock_options) {
        Ok(data) => data,
        Err(()) => return StoredAuthRead::Invalid,
    };
    match data {
        Value::Null => StoredAuthRead::Invalid,
        Value::Object(mut credentials) => match credentials.remove(provider) {
            Some(credential) => StoredAuthRead::Credential(credential),
            None => StoredAuthRead::Missing,
        },
        _ => StoredAuthRead::Missing,
    }
}

/// Match Pi 1.4.0 `AuthStorage.read` for one provider: cached BOM-tolerant
/// snapshot lookup that resolves a stored `api_key` value later in the gate.
pub(crate) fn read_stored_auth(
    agent_dir: &std::path::Path,
    provider: &str,
) -> StoredAuthRead {
    read_stored_auth_with_options(agent_dir, provider, PiAuthLockOptions::default())
}

/// Match Pi 1.4.0 `AuthStorage.read` for one provider: a snapshot from the
/// BOM-tolerant parse of `auth.json` returning the stored credential untouched.
#[cfg(test)]
pub(crate) fn stored_auth_credential(
    agent_dir: &std::path::Path,
    provider: &str,
) -> Option<Value> {
    match read_stored_auth(agent_dir, provider) {
        StoredAuthRead::Credential(credential) => Some(credential),
        StoredAuthRead::Missing | StoredAuthRead::Invalid => None,
    }
}

/// JavaScript truthiness for a stored credential: the SDK treats `null`,
/// `false`, `0`, and `""` exactly like a missing entry.
pub(crate) fn credential_is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

const PI_OAUTH_MINIMUM_VALIDITY_MS: i64 = 5 * 60 * 1000;
const PI_OAUTH_TOKEN_EXPIRY_SKEW_MS: i64 = 60_000;
const PI_OAUTH_REFRESH_TIMEOUT: Duration = Duration::from_secs(15);
const PI_OAUTH_TOKEN_MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const RADIUS_OAUTH_CLIENT_ID: &str = "pi-gateway";

/// Stored Pi OAuth credential shape (`ReadOnlyAuthStorage` validates the same
/// required fields). Never derive `Debug`/`Display`: this carries secrets.
struct OAuthCredential {
    access: String,
    refresh: String,
    expires_ms: f64,
}

impl OAuthCredential {
    fn parse(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        if object.get("type").and_then(Value::as_str) != Some("oauth") {
            return None;
        }
        let access = oauth_token_string(object.get("access"))?;
        let refresh = oauth_token_string(object.get("refresh"))?;
        let expires_ms = object
            .get("expires")
            .and_then(Value::as_f64)
            .filter(|expires| expires.is_finite())?;
        Some(Self {
            access: access.to_string(),
            refresh: refresh.to_string(),
            expires_ms,
        })
    }

    /// `Models.resolveRefreshCredential`: expired when `Date.now() >= expires`.
    fn expired_at(&self, now_ms: i64) -> bool {
        now_ms as f64 >= self.expires_ms
    }

    /// `resolveStoredOAuth`: refresh when the token has less than the minimum
    /// validity window remaining (`Date.now() + min >= expires`).
    fn expires_within(&self, now_ms: i64, minimum_validity_ms: i64) -> bool {
        now_ms as f64 + minimum_validity_ms as f64 >= self.expires_ms
    }
}

fn oauth_token_string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

fn oauth_credential_shape_valid(value: &Value) -> bool {
    OAuthCredential::parse(value).is_some()
}

fn oauth_number_value(value: f64) -> Value {
    if value.fract() == 0.0 && value >= i64::MIN as f64 && value <= i64::MAX as f64 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// Upstream `configureRadiusProviders` strips a trailing `/v1`, then the
/// gateway token endpoint resolves `/v1/oauth/token` against that origin.
fn radius_oauth_token_url(base_url: &str) -> Option<String> {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let gateway = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let scheme_end = gateway.find("://").map(|index| index + 3)?;
    let (scheme_prefix, rest) = gateway.split_at(scheme_end);
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix("/v1").unwrap_or(rest);
    let rest = rest.trim_end_matches('/');
    if rest.is_empty() {
        return None;
    }
    let base = reqwest::Url::parse(&format!("{scheme_prefix}{rest}")).ok()?;
    if !matches!(base.scheme(), "http" | "https") {
        return None;
    }
    base.join("/v1/oauth/token")
        .ok()
        .map(|url| url.to_string())
}

/// Return header from a Radius token response, or `None` for any failure.
/// Error paths deliberately carry no response body or credential material.
fn post_radius_oauth_refresh(
    token_url: &str,
    refresh_token: &str,
    timeout: Duration,
) -> Option<Value> {
    let url = token_url.to_string();
    let refresh = refresh_token.to_string();
    std::thread::scope(|scope| {
        scope
            .spawn(move || -> Option<Value> {
                let client = reqwest::blocking::Client::builder()
                    .timeout(timeout)
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .ok()?;
                let response = client
                    .post(&url)
                    .header("accept", "application/json")
                    .form(&[
                        ("grant_type", "refresh_token"),
                        ("client_id", RADIUS_OAUTH_CLIENT_ID),
                        ("refresh_token", refresh.as_str()),
                    ])
                    .send()
                    .ok()?;
                if response.status().as_u16() != 200 {
                    return None;
                }
                let bytes = response.bytes().ok()?;
                if bytes.len() > PI_OAUTH_TOKEN_MAX_RESPONSE_BYTES {
                    return None;
                }
                serde_json::from_slice(&bytes).ok()
            })
            .join()
            .ok()
            .flatten()
    })
}

/// Match Pi 1.4.0 Radius `requestOAuthToken`: subtract the 60s expiry skew,
/// require a well-formed rotated token, and preserve only canonical fields.
fn refresh_credential_from_token_response(response: &Value, now_ms: i64) -> Option<Value> {
    let object = response.as_object()?;
    let access = oauth_token_string(object.get("access_token"))?;
    let refresh = oauth_token_string(object.get("refresh_token"))?;
    let expires_in = object
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)?;
    let expires_ms = now_ms as f64 + expires_in * 1000.0 - PI_OAUTH_TOKEN_EXPIRY_SKEW_MS as f64;
    if !expires_ms.is_finite() {
        return None;
    }
    let mut credential = serde_json::Map::new();
    credential.insert("type".to_string(), json!("oauth"));
    credential.insert("access".to_string(), json!(access));
    credential.insert("refresh".to_string(), json!(refresh));
    credential.insert("expires".to_string(), oauth_number_value(expires_ms));
    if let Some(scope) = object.get("scope").and_then(Value::as_str) {
        credential.insert("scope".to_string(), json!(scope));
    }
    Some(Value::Object(credential))
}

fn refresh_radius_oauth_credential(
    token_url: &str,
    refresh_token: &str,
    now_ms: i64,
) -> Option<Value> {
    let response = post_radius_oauth_refresh(
        token_url,
        refresh_token,
        PI_OAUTH_REFRESH_TIMEOUT,
    )?;
    refresh_credential_from_token_response(&response, now_ms)
}

static OAUTH_REFRESH_LOCKS: LazyLock<
    Mutex<std::collections::HashMap<std::path::PathBuf, std::sync::Arc<Mutex<()>>>>,
> = LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

fn oauth_refresh_lock(path: &std::path::Path) -> std::sync::Arc<Mutex<()>> {
    let mut locks = OAUTH_REFRESH_LOCKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(lock) = locks.get(path) {
        return lock.clone();
    }
    let lock = std::sync::Arc::new(Mutex::new(()));
    locks.insert(path.to_path_buf(), lock.clone());
    lock
}

fn update_auth_snapshot(
    path: &std::path::Path,
    data: Value,
    revision: Option<AuthFileRevision>,
) {
    let mut snapshots = AUTH_FILE_SNAPSHOTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let entry = snapshots
        .entry(path.to_path_buf())
        .or_insert_with(|| AuthFileSnapshot {
            data: json!({}),
            revision: None,
            reload: None,
        });
    entry.data = data;
    entry.revision = revision;
}

fn write_credential_atomic(path: &std::path::Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;

    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("auth.json");
    let temp = path.with_file_name(format!(
        ".{file_name}.{}.tmp",
        crate::orchestration_engine::uuid_v4()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options.open(&temp).and_then(|mut file| {
        file.write_all(content.as_bytes())?;
        file.sync_all()
    });
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    match std::fs::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            Err(error)
        }
    }
}

const PI_AUTH_LOCK_STALE: Duration = Duration::from_millis(30_000);
const PI_AUTH_LOCK_WAIT: Duration = Duration::from_millis(30_000);
const PI_AUTH_LOCK_MAX_DELAY: Duration = Duration::from_millis(2_000);
const PI_AUTH_LOCK_MAX_WINDOWS_PERMISSION_RETRIES: u32 = 5;
/// `proper-lockfile` defaults a held lock's refresh interval to `stale / 2`
/// clamped to at most `stale / 2` and at least 1s. Pi 1.4.0 passes
/// `stale: 30_000` and no `update`, so the heartbeat runs every 15s; a
/// transient stat/utimes error retries after 1s while the lock is still fresh.
const PI_AUTH_LOCK_UPDATE: Duration = Duration::from_millis(15_000);
const PI_AUTH_LOCK_UPDATE_RETRY: Duration = Duration::from_millis(1_000);

/// Pi 1.4.0 `FileAuthStorageBackend.withLockAsync` passes
/// `proper-lockfile` a 30s stale threshold and a 30s acquisition deadline.
#[derive(Clone, Copy)]
struct PiAuthLockOptions {
    stale: Duration,
    wait: Duration,
    max_delay: Duration,
    max_windows_permission_retries: u32,
    update: Duration,
}

impl Default for PiAuthLockOptions {
    fn default() -> Self {
        Self {
            stale: PI_AUTH_LOCK_STALE,
            wait: PI_AUTH_LOCK_WAIT,
            max_delay: PI_AUTH_LOCK_MAX_DELAY,
            max_windows_permission_retries: PI_AUTH_LOCK_MAX_WINDOWS_PERMISSION_RETRIES,
            update: PI_AUTH_LOCK_UPDATE,
        }
    }
}

/// `proper-lockfile` appends `.lock` to the auth path and locks by atomically
/// creating that directory.
fn pi_auth_lock_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut lock_name = path.as_os_str().to_os_string();
    lock_name.push(".lock");
    std::path::PathBuf::from(lock_name)
}

enum PiAuthLockAttemptError {
    Locked,
    WindowsPermission,
    Fatal,
}

fn classify_pi_auth_lock_error(error: &std::io::Error) -> PiAuthLockAttemptError {
    if error.kind() == std::io::ErrorKind::AlreadyExists {
        return PiAuthLockAttemptError::Locked;
    }
    // On Windows a just-removed lock directory can remain delete-pending and
    // reject mkdir with EPERM until other handles close.
    if cfg!(windows) && error.kind() == std::io::ErrorKind::PermissionDenied {
        return PiAuthLockAttemptError::WindowsPermission;
    }
    PiAuthLockAttemptError::Fatal
}

/// `proper-lockfile` lock attempt: create the lock directory, or when it
/// already exists reclaim it if its mtime is strictly older than `stale`, then
/// retry once without a stale check so a racing owner cannot be evicted.
/// Returns the directory mtime observed immediately after acquisition.
fn try_acquire_pi_auth_lock_once(
    lock_path: &std::path::Path,
    stale: Duration,
    now: std::time::SystemTime,
) -> Result<std::time::SystemTime, PiAuthLockAttemptError> {
    let mut allow_stale = !stale.is_zero();
    loop {
        match std::fs::create_dir(lock_path) {
            Ok(()) => {
                return match std::fs::metadata(lock_path)
                    .and_then(|metadata| metadata.modified())
                {
                    Ok(mtime) => Ok(mtime),
                    Err(_) => {
                        let _ = std::fs::remove_dir(lock_path);
                        Err(PiAuthLockAttemptError::Fatal)
                    }
                };
            }
            Err(error) => match classify_pi_auth_lock_error(&error) {
                PiAuthLockAttemptError::Locked => {}
                other => return Err(other),
            },
        }
        if !allow_stale {
            return Err(PiAuthLockAttemptError::Locked);
        }
        let metadata = match std::fs::metadata(lock_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                allow_stale = false;
                continue;
            }
            Err(error) => return Err(classify_pi_auth_lock_error(&error)),
        };
        let modified = metadata
            .modified()
            .map_err(|_| PiAuthLockAttemptError::Fatal)?;
        let is_stale = now.duration_since(modified).is_ok_and(|age| age > stale);
        if !is_stale {
            return Err(PiAuthLockAttemptError::Locked);
        }
        match std::fs::remove_dir(lock_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(classify_pi_auth_lock_error(&error)),
        }
        allow_stale = false;
    }
}

fn pi_auth_lock_retry_delay(retry: u32, max_delay: Duration, remaining: Duration) -> Duration {
    let base_cap_ms = (max_delay.as_millis() as u64 / 2).max(1);
    let base_ms = 10u64
        .saturating_mul(1u64 << retry.min(20))
        .min(base_cap_ms);
    let jitter = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| u64::from(duration.subsec_nanos() % 1000))
        .unwrap_or(0);
    let delay_ms = (base_ms.saturating_mul(1000 + jitter) + 999) / 1000;
    Duration::from_millis(delay_ms).min(remaining)
}

fn acquire_pi_auth_lock_with<N>(
    lock_path: &std::path::Path,
    options: PiAuthLockOptions,
    now: N,
) -> Result<PiAuthLockGuard, ()>
where
    N: Fn() -> std::time::SystemTime,
{
    let started = std::time::Instant::now();
    let mut retry: u32 = 0;
    let mut windows_permission_retries: u32 = 0;
    loop {
        match try_acquire_pi_auth_lock_once(lock_path, options.stale, now()) {
            Ok(mtime) => {
                let shared = std::sync::Arc::new(PiAuthLockShared {
                    state: Mutex::new(PiAuthLockState {
                        mtime,
                        last_update: std::time::SystemTime::now(),
                        compromised: false,
                        released: false,
                    }),
                    wake: std::sync::Condvar::new(),
                });
                let heartbeat_path = lock_path.to_path_buf();
                let heartbeat_shared = shared.clone();
                let heartbeat = std::thread::Builder::new()
                    .name("pi-auth-lock-heartbeat".to_string())
                    .spawn(move || {
                        pi_auth_lock_heartbeat_loop(
                            heartbeat_path,
                            heartbeat_shared,
                            options.stale,
                            options.update,
                        );
                    });
                return match heartbeat {
                    Ok(handle) => Ok(PiAuthLockGuard {
                        path: Some(lock_path.to_path_buf()),
                        shared,
                        heartbeat: Some(handle),
                    }),
                    Err(_) => {
                        let _ = std::fs::remove_dir(lock_path);
                        Err(())
                    }
                };
            }
            Err(PiAuthLockAttemptError::Fatal) => return Err(()),
            Err(error) => {
                let elapsed = started.elapsed();
                if elapsed >= options.wait {
                    return Err(());
                }
                if matches!(error, PiAuthLockAttemptError::WindowsPermission) {
                    windows_permission_retries = windows_permission_retries.saturating_add(1);
                    if windows_permission_retries > options.max_windows_permission_retries {
                        return Err(());
                    }
                }
                let remaining = options.wait.checked_sub(elapsed).unwrap_or_default();
                let delay = pi_auth_lock_retry_delay(retry, options.max_delay, remaining);
                retry = retry.saturating_add(1);
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
            }
        }
    }
}

struct PiAuthLockState {
    mtime: std::time::SystemTime,
    last_update: std::time::SystemTime,
    compromised: bool,
    released: bool,
}

struct PiAuthLockShared {
    state: Mutex<PiAuthLockState>,
    wake: std::sync::Condvar,
}

fn pi_auth_lock_is_over_threshold(
    last_update: std::time::SystemTime,
    stale: Duration,
    now: std::time::SystemTime,
) -> bool {
    last_update
        .checked_add(stale)
        .map_or(true, |deadline| deadline < now)
}

fn set_pi_auth_lock_mtime(
    path: &std::path::Path,
    mtime: std::time::SystemTime,
) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        let directory = std::fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        directory.set_modified(mtime)
    }
    #[cfg(unix)]
    {
        let directory = std::fs::File::open(path)?;
        directory.set_modified(mtime)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (path, mtime);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "lock heartbeat unsupported",
        ))
    }
}

fn read_pi_auth_lock_mtime(path: &std::path::Path) -> std::io::Result<std::time::SystemTime> {
    std::fs::metadata(path)?
        .modified()
        .map_err(|_| std::io::Error::other("lock mtime unavailable"))
}

fn pi_auth_lock_mark_compromised(state: &mut PiAuthLockState) {
    state.compromised = true;
    state.released = true;
}

/// One `proper-lockfile` `updateLock` tick. The held directory mtime must still
/// equal the mtime we last set; a missing directory, a foreign mtime, or an
/// update failure past `stale` marks the lock compromised and stops refreshing.
/// A fresh lock recovers from a transient stat/utimes error after 1s.
fn pi_auth_lock_heartbeat_tick_locked(
    lock_path: &std::path::Path,
    state: &mut PiAuthLockState,
    stale: Duration,
    update: Duration,
    now: std::time::SystemTime,
) -> Option<Duration> {
    if state.released || state.compromised {
        return None;
    }
    let metadata = match std::fs::metadata(lock_path) {
        Ok(metadata) => metadata,
        Err(error) => {
            if error.kind() == std::io::ErrorKind::NotFound
                || pi_auth_lock_is_over_threshold(state.last_update, stale, now)
            {
                pi_auth_lock_mark_compromised(state);
                return None;
            }
            return Some(PI_AUTH_LOCK_UPDATE_RETRY);
        }
    };
    let observed = match metadata.modified() {
        Ok(observed) => observed,
        Err(_) => {
            pi_auth_lock_mark_compromised(state);
            return None;
        }
    };
    if observed != state.mtime {
        pi_auth_lock_mark_compromised(state);
        return None;
    }
    let update_result = set_pi_auth_lock_mtime(lock_path, now);
    if state.released {
        return None;
    }
    let over_threshold = pi_auth_lock_is_over_threshold(state.last_update, stale, now);
    let refreshed = match update_result {
        Ok(()) => read_pi_auth_lock_mtime(lock_path),
        Err(error) => Err(error),
    };
    match refreshed {
        Ok(actual) => {
            state.mtime = actual;
            state.last_update = now;
            Some(update)
        }
        Err(error) => {
            if error.kind() == std::io::ErrorKind::NotFound || over_threshold {
                pi_auth_lock_mark_compromised(state);
                None
            } else {
                Some(PI_AUTH_LOCK_UPDATE_RETRY)
            }
        }
    }
}

fn pi_auth_lock_heartbeat_tick(
    lock_path: &std::path::Path,
    shared: &PiAuthLockShared,
    stale: Duration,
    update: Duration,
    now: std::time::SystemTime,
) -> Option<Duration> {
    let mut state = shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    pi_auth_lock_heartbeat_tick_locked(lock_path, &mut state, stale, update, now)
}

fn pi_auth_lock_heartbeat_loop(
    lock_path: std::path::PathBuf,
    shared: std::sync::Arc<PiAuthLockShared>,
    stale: Duration,
    update: Duration,
) {
    let mut deadline = std::time::Instant::now() + update;
    loop {
        let state = shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.released || state.compromised {
            return;
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            drop(state);
            match pi_auth_lock_heartbeat_tick(
                &lock_path,
                &shared,
                stale,
                update,
                std::time::SystemTime::now(),
            ) {
                Some(next_delay) => deadline = std::time::Instant::now() + next_delay,
                None => return,
            }
            continue;
        }
        let remaining = deadline.saturating_duration_since(now);
        let (state, _) = shared
            .wake
            .wait_timeout(state, remaining)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.released || state.compromised {
            return;
        }
        drop(state);
    }
}

struct PiAuthLockGuard {
    path: Option<std::path::PathBuf>,
    shared: std::sync::Arc<PiAuthLockShared>,
    heartbeat: Option<std::thread::JoinHandle<()>>,
}

impl PiAuthLockGuard {
    fn is_compromised(&self) -> bool {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .compromised
    }

    fn ensure_not_compromised(&self) -> Result<(), ()> {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.compromised || state.released {
            return Err(());
        }
        let Some(path) = self.path.as_ref() else {
            return Err(());
        };
        // Pi 1.4.0 checks the onCompromised flag at each `withLockAsync`
        // checkpoint; mirror the held mtime identity synchronously too so a
        // lost lock fails closed even before the next heartbeat tick.
        match std::fs::metadata(path).and_then(|metadata| metadata.modified()) {
            Ok(observed) if observed == state.mtime => Ok(()),
            _ => {
                pi_auth_lock_mark_compromised(&mut state);
                Err(())
            }
        }
    }

    #[cfg(test)]
    fn tick_heartbeat_for_test(
        &self,
        stale: Duration,
        update: Duration,
        now: std::time::SystemTime,
    ) -> Option<Duration> {
        let Some(path) = self.path.as_ref() else {
            return None;
        };
        pi_auth_lock_heartbeat_tick(path, &self.shared, stale, update, now)
    }

    fn stop_heartbeat(&mut self) {
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.released = true;
            self.shared.wake.notify_all();
        }
        if let Some(handle) = self.heartbeat.take() {
            let _ = handle.join();
        }
    }

    fn release(mut self) -> Result<(), ()> {
        self.release_inner()
    }

    fn release_inner(&mut self) -> Result<(), ()> {
        let Some(path) = self.path.take() else {
            return Ok(());
        };
        self.stop_heartbeat();
        let compromised = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .compromised;
        if compromised {
            // `proper-lockfile` marks a compromised lock released and its
            // release callback returns ERELEASED without removing the
            // directory, which may now belong to a newer holder.
            return Err(());
        }
        match std::fs::remove_dir(&path) {
            Ok(()) => Ok(()),
            // `proper-lockfile` removeLock ignores ENOENT.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(()),
        }
    }
}

impl Drop for PiAuthLockGuard {
    fn drop(&mut self) {
        let _ = self.release_inner();
    }
}

fn js_json_provider_lookup(root: &Value, provider: &str) -> Option<Value> {
    match root {
        Value::Object(map) => map.get(provider).cloned(),
        Value::Array(items) => {
            if provider == "length" {
                Some(json!(items.len()))
            } else {
                js_json_index(provider).and_then(|index| items.get(index).cloned())
            }
        }
        Value::String(text) => {
            if provider == "length" {
                Some(json!(text.encode_utf16().count()))
            } else {
                js_json_index(provider).and_then(|index| {
                    text.encode_utf16()
                        .nth(index)
                        .map(|unit| Value::String(String::from_utf16_lossy(&[unit])))
                })
            }
        }
        Value::Number(_) | Value::Bool(_) | Value::Null => None,
    }
}

fn js_json_index(key: &str) -> Option<usize> {
    if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if key.len() > 1 && key.starts_with('0') {
        return None;
    }
    key.parse::<usize>().ok()
}

fn js_json_spread(root: &Value) -> serde_json::Map<String, Value> {
    match root {
        Value::Object(map) => map.clone(),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(index, item)| (index.to_string(), item.clone()))
            .collect(),
        Value::String(text) => text
            .encode_utf16()
            .enumerate()
            .map(|(index, unit)| {
                (
                    index.to_string(),
                    Value::String(String::from_utf16_lossy(&[unit])),
                )
            })
            .collect(),
        Value::Number(_) | Value::Bool(_) | Value::Null => serde_json::Map::new(),
    }
}

/// Match Pi 1.4.0 `AuthStorage.modify`: serialized read-modify-write of one
/// provider entry from disk (never the cached snapshot). The cross-process
/// auth.json.lock directory is held across the read/modify/write and released
/// on every exit path; release failures are ignored like the async
/// `withLockAsync` finally block. Returning `None` from `modify` leaves the
/// file untouched, refreshes the cached data and revision from disk, and
/// resolves with the current entry. A successful write preserves all other
/// providers/root fields and invalidates the cached revision so the next
/// `readLatestData` reloads from disk. Like upstream, only a `null` root
/// rejects before the modifier; arrays and primitives are accepted and merge
/// through JavaScript object-spread semantics. Upstream's `AbortSignal`
/// option is not representable here, so there is no cancellation point
/// between lock acquisition, the modifier, and the write.
fn modify_auth_credential_with_lock_options<F>(
    path: &std::path::Path,
    provider: &str,
    modify: F,
    lock_options: PiAuthLockOptions,
) -> Result<Option<Value>, ()>
where
    F: FnOnce(Option<&Value>) -> Result<Option<Value>, ()>,
{
    ensure_pi_auth_file_exists(path).map_err(|_| ())?;
    let lock = acquire_pi_auth_lock_with(
        &pi_auth_lock_path(path),
        lock_options,
        std::time::SystemTime::now,
    )?;
    let outcome = (|| -> Result<Option<Value>, ()> {
        lock.ensure_not_compromised()?;
        let content = read_auth_file_content(path)?;
        let parsed = parse_auth_file_content(&content)?;
        if parsed.is_null() {
            return Err(());
        }
        let current_credential = js_json_provider_lookup(&parsed, provider);
        let modify_result = modify(current_credential.as_ref())?;
        lock.ensure_not_compromised()?;
        match modify_result {
            Some(next_value) => {
                let mut merged_data = js_json_spread(&parsed);
                merged_data.insert(provider.to_string(), next_value.clone());
                let merged = Value::Object(merged_data);
                let serialized = serde_json::to_string_pretty(&merged).map_err(|_| ())?;
                lock.ensure_not_compromised()?;
                write_credential_atomic(path, &serialized).map_err(|_| ())?;
                lock.ensure_not_compromised()?;
                update_auth_snapshot(path, merged, None);
                Ok(Some(next_value))
            }
            None => {
                let loaded_revision = auth_file_revision(path);
                lock.ensure_not_compromised()?;
                update_auth_snapshot(path, parsed, loaded_revision);
                Ok(current_credential)
            }
        }
    })();
    let _ = lock.release();
    outcome
}

/// Match Pi 1.4.0 `resolveProviderAuth`/`resolveStoredOAuth` for one stored
/// OAuth credential. The stored credential owns the provider: malformed,
/// unsupported, expired-without-refresh, failed-refresh, or unpersistable
/// credentials all fail closed and never fall back to ambient auth.
fn resolve_stored_oauth_credential_with_transport<F>(
    agent_dir: &std::path::Path,
    provider: &str,
    oauth_token_url: Option<&str>,
    now_ms: i64,
    minimum_validity_ms: Option<i64>,
    refresh: F,
) -> Option<OAuthCredential>
where
    F: Fn(&str, &str, i64) -> Option<Value>,
{
    resolve_stored_oauth_credential_with_transport_and_lock_options(
        agent_dir,
        provider,
        oauth_token_url,
        now_ms,
        minimum_validity_ms,
        refresh,
        PiAuthLockOptions::default(),
    )
}

fn resolve_stored_oauth_credential_with_transport_and_lock_options<F>(
    agent_dir: &std::path::Path,
    provider: &str,
    oauth_token_url: Option<&str>,
    now_ms: i64,
    minimum_validity_ms: Option<i64>,
    refresh: F,
    lock_options: PiAuthLockOptions,
) -> Option<OAuthCredential>
where
    F: Fn(&str, &str, i64) -> Option<Value>,
{
    let oauth_token_url = oauth_token_url?;
    let minimum_validity =
        PI_OAUTH_MINIMUM_VALIDITY_MS.max(minimum_validity_ms.unwrap_or(0));
    let credential = match read_stored_auth_with_options(agent_dir, provider, lock_options) {
        StoredAuthRead::Credential(value) if credential_is_truthy(&value) => value,
        _ => return None,
    };
    let credential = OAuthCredential::parse(&credential)?;
    let expires_soon =
        |credential: &OAuthCredential| credential.expires_within(now_ms, minimum_validity);
    if !expires_soon(&credential) {
        return Some(credential);
    }
    let path = agent_dir.join("auth.json");
    let lock = oauth_refresh_lock(&path);
    let _refresh_guard = lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let post_value = match modify_auth_credential_with_lock_options(
        &path,
        provider,
        |current| {
            let Some(current_value) = current else {
                return Ok(None);
            };
            let current_credential = OAuthCredential::parse(current_value).ok_or(())?;
            if !expires_soon(&current_credential) {
                // Another caller or process already refreshed.
                return Ok(None);
            }
            let refreshed_value =
                refresh(oauth_token_url, &current_credential.refresh, now_ms).ok_or(())?;
            let refreshed = OAuthCredential::parse(&refreshed_value).ok_or(())?;
            if refreshed.expired_at(now_ms) {
                return Err(());
            }
            Ok(Some(refreshed_value))
        },
        lock_options,
    ) {
        Ok(Some(value)) => value,
        Ok(None) | Err(()) => return None,
    };
    let resolved = OAuthCredential::parse(&post_value)?;
    if minimum_validity_ms.is_some() && expires_soon(&resolved) {
        return None;
    }
    if resolved.expired_at(now_ms) {
        return None;
    }
    Some(resolved)
}

fn resolve_stored_oauth_credential(
    agent_dir: &std::path::Path,
    provider: &str,
    oauth_token_url: Option<&str>,
    now_ms: i64,
    minimum_validity_ms: Option<i64>,
) -> Option<OAuthCredential> {
    resolve_stored_oauth_credential_with_transport(
        agent_dir,
        provider,
        oauth_token_url,
        now_ms,
        minimum_validity_ms,
        refresh_radius_oauth_credential,
    )
}

const PI_AUTH_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const PI_AUTH_COMMAND_MAX_BUFFER_BYTES: usize = 1024 * 1024;

/// Pi 1.4.0 `resolve-config-value.ts` caches every shell command result for
/// the process lifetime under the full `!command` string (including failures).
static PI_AUTH_COMMAND_CACHE: LazyLock<Mutex<std::collections::HashMap<String, Option<String>>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

fn credential_env_value(credential: &Value, name: &str) -> Option<String> {
    credential
        .get("env")
        .and_then(Value::as_object)
        .and_then(|env| env.get(name))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

enum PiAuthShellError {
    NotExecuted,
    Failed,
}

fn spawn_missing_executable(message: &str) -> bool {
    let normalized = message.to_ascii_lowercase();
    normalized.contains("enoent")
        || normalized.contains("os error 2")
        || normalized.contains("cannot find the file")
        || normalized.contains("program not found")
        || normalized.contains("no such file")
}

fn run_pi_auth_shell(
    mut command: ProcessCommand,
    stdin_command: Option<&str>,
    command_environment: Option<&[(String, String)]>,
    timeout: Duration,
) -> Result<Option<String>, PiAuthShellError> {
    if let Some(environment) = command_environment {
        command.env_clear();
        for (key, value) in environment {
            command.env(key, value);
        }
    }
    if stdin_command.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    command.stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let options = CliCommandOptions {
        max_buffer_bytes: PI_AUTH_COMMAND_MAX_BUFFER_BYTES,
        output_mode: CliOutputMode::Error,
    };
    match run_command_capture_with_timeout(
        command,
        timeout,
        stdin_command.map(str::to_string),
        options,
    ) {
        Ok(capture) => {
            if capture.timed_out || capture.code != 0 {
                return Ok(None);
            }
            let value = capture.stdout.trim();
            Ok((!value.is_empty()).then(|| value.to_string()))
        }
        Err(CliCommandError::Spawn(message)) if spawn_missing_executable(&message) => {
            Err(PiAuthShellError::NotExecuted)
        }
        Err(CliCommandError::Internal(_)) => Err(PiAuthShellError::Failed),
        Err(_) => Ok(None),
    }
}

#[cfg(windows)]
fn find_pi_auth_bash_shell(env_value: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    for key in ["ProgramFiles", "ProgramFiles(x86)"] {
        let Some(base) = env_value(key).filter(|value| !value.is_empty()) else {
            continue;
        };
        let candidate = std::path::Path::new(&base)
            .join("Git")
            .join("bin")
            .join("bash.exe");
        if std::fs::metadata(&candidate).is_ok() {
            return Some(candidate.to_string_lossy().to_string());
        }
    }
    let mut candidates = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("bash.exe"));
    }
    if let Some(path) = env_value("PATH").filter(|value| !value.is_empty()) {
        for directory in std::env::split_paths(std::ffi::OsStr::new(path.as_str())) {
            candidates.push(directory.join("bash.exe"));
        }
    }
    candidates
        .into_iter()
        .find(|candidate| std::fs::metadata(candidate).is_ok())
        .map(|candidate| candidate.to_string_lossy().to_string())
}

#[cfg(windows)]
fn is_conventional_windows_wsl_bash_path(normalized: &str) -> bool {
    let bytes = normalized.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_lowercase()
        || bytes[1] != b':'
        || bytes[2] != b'\\'
    {
        return false;
    }
    let rest = &normalized[2..];
    rest == "\\windows\\system32\\bash.exe" || rest == "\\windows\\sysnative\\bash.exe"
}

#[cfg(windows)]
fn is_legacy_wsl_bash_path(
    path: &str,
    env_value: &dyn Fn(&str) -> Option<String>,
) -> bool {
    let normalized = path.replace('/', "\\").to_ascii_lowercase();
    let Some(system_root) = env_value("SystemRoot").filter(|value| !value.is_empty()) else {
        return is_conventional_windows_wsl_bash_path(&normalized);
    };
    let root = system_root.replace('/', "\\").to_ascii_lowercase();
    let root = root.trim_end_matches('\\');
    let bytes = root.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_lowercase() || bytes[1] != b':' || bytes[2] != b'\\' {
        return false;
    }
    normalized == format!("{root}\\system32\\bash.exe")
        || normalized == format!("{root}\\sysnative\\bash.exe")
}

#[cfg(windows)]
fn execute_pi_auth_command_uncached(
    command_config: &str,
    env_value: &dyn Fn(&str) -> Option<String>,
    command_environment: Option<&[(String, String)]>,
    timeout: Duration,
) -> Option<String> {
    let command = command_config.strip_prefix('!')?;
    if let Some(bash) = find_pi_auth_bash_shell(env_value) {
        let stdin_command = if is_legacy_wsl_bash_path(&bash, env_value) {
            Some(command.to_string())
        } else {
            None
        };
        let mut builder = ProcessCommand::new(&bash);
        if stdin_command.is_some() {
            builder.arg("-s");
        } else {
            builder.arg("-c").arg(command);
        }
        match run_pi_auth_shell(
            builder,
            stdin_command.as_deref(),
            command_environment,
            timeout,
        ) {
            Ok(value) => return value,
            Err(PiAuthShellError::NotExecuted) => {}
            Err(PiAuthShellError::Failed) => return None,
        }
    }
    use std::os::windows::process::CommandExt;
    let shell = env_value("ComSpec")
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "cmd.exe".to_string());
    let mut builder = ProcessCommand::new(shell);
    builder.args(["/D", "/S", "/C"]);
    // Node execSync passes the command line through `windowsVerbatimArguments`
    // as one outer-quoted argument; `cmd /S` strips only that outer pair, so
    // inner quotes are preserved instead of being backslash-escaped.
    builder.raw_arg(format!("\"{command}\""));
    match run_pi_auth_shell(builder, None, command_environment, timeout) {
        Ok(value) => value,
        Err(_) => None,
    }
}

#[cfg(not(windows))]
fn execute_pi_auth_command_uncached(
    command_config: &str,
    _env_value: &dyn Fn(&str) -> Option<String>,
    command_environment: Option<&[(String, String)]>,
    timeout: Duration,
) -> Option<String> {
    let command = command_config.strip_prefix('!')?;
    let mut builder = ProcessCommand::new("/bin/sh");
    builder.args(["-c", command]);
    match run_pi_auth_shell(builder, None, command_environment, timeout) {
        Ok(value) => value,
        Err(_) => None,
    }
}

fn execute_pi_auth_command(
    command_config: &str,
    env_value: &dyn Fn(&str) -> Option<String>,
    command_environment: Option<&[(String, String)]>,
    timeout: Duration,
) -> Option<String> {
    if !command_config.starts_with('!') {
        return None;
    }
    if let Some(cached) = PI_AUTH_COMMAND_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(command_config)
    {
        return cached.clone();
    }
    let result = execute_pi_auth_command_uncached(
        command_config,
        env_value,
        command_environment,
        timeout,
    );
    PI_AUTH_COMMAND_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(command_config.to_string(), result.clone());
    result
}

/// Upstream `resolveConfigValue` for a stored `api_key`: `$NAME`
/// interpolation consults the credential's `env` map first and then the
/// effective environment, and the whole value must resolve. A leading
/// `!command` is executed by `AuthStorage.read` with a 10s timeout, inherited
/// effective environment, and trimmed stdout; empty output or a failed shell
/// leaves the key unresolved.
pub(crate) fn auth_key_resolves(
    raw: &str,
    credential: &Value,
    env_value: &dyn Fn(&str) -> Option<String>,
    command_environment: Option<&[(String, String)]>,
) -> bool {
    if raw.starts_with('!') {
        return execute_pi_auth_command(
            raw,
            env_value,
            command_environment,
            PI_AUTH_COMMAND_TIMEOUT,
        )
        .is_some();
    }
    let env_names = config_value_env_var_names(raw);
    if env_names.is_empty() {
        return !raw.is_empty();
    }
    env_names.iter().all(|name| {
        credential_env_value(credential, name)
            .or_else(|| env_value(name).filter(|value| !value.is_empty()))
            .is_some()
    })
}

/// Match Pi 1.4.0 `AuthStorage.read` + `Models.checkAuth` for a stored
/// `api_key` credential after its key has been resolved (including `!command`
/// execution). A resolved key wins; otherwise the built-in provider falls back
/// to `OPENCODE_API_KEY`, except a Radius overlay without an inherited API-key
/// handler.
fn stored_api_key_configured(
    credential: &Value,
    provider: &OpenCodeProviderAuth,
    env_value: &dyn Fn(&str) -> Option<String>,
    command_environment: Option<&[(String, String)]>,
) -> bool {
    let resolved = match credential.get("key") {
        None => false,
        Some(Value::String(raw)) => {
            auth_key_resolves(raw, credential, env_value, command_environment)
        }
        // `AuthStorage.read` resolves a defined `api_key.key` and throws for a
        // non-string before provider composition is checked.
        Some(_) => return false,
    };
    if !provider.api_key_handler {
        return false;
    }
    resolved || (!provider.radius_oauth && opencode_env_configured(env_value))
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

fn is_number(value: &Value) -> bool {
    value.as_f64().is_some_and(f64::is_finite)
}

fn is_positive_number(value: &Value) -> bool {
    value
        .as_f64()
        .is_some_and(|number| number.is_finite() && number > 0.0)
}

fn is_integer_in_range(value: &Value, minimum: f64, maximum: f64) -> bool {
    value.as_f64().is_some_and(|number| {
        number.is_finite() && number.fract() == 0.0 && number >= minimum && number <= maximum
    })
}

fn is_non_empty_string(value: &Value) -> bool {
    value.as_str().is_some_and(|text| !text.is_empty())
}

fn optional_min_string_fields(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> bool {
    keys.iter().all(|key| match obj.get(*key) {
        None => true,
        Some(value) => is_non_empty_string(value),
    })
}

fn optional_boolean_fields(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> bool {
    keys.iter().all(|key| match obj.get(*key) {
        None => true,
        Some(value) => value.is_boolean(),
    })
}

fn validate_headers(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|headers| headers.values().all(Value::is_string))
}

fn validate_input_modalities(value: &Value) -> bool {
    value.as_array().is_some_and(|items| {
        items
            .iter()
            .all(|item| matches!(item.as_str(), Some("text") | Some("image")))
    })
}

fn validate_optional_positive_fields(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> bool {
    keys.iter().all(|key| match obj.get(*key) {
        None => true,
        Some(value) => is_positive_number(value),
    })
}

fn validate_thinking_level_map(value: &Value) -> bool {
    value.as_object().is_some_and(|map| {
        [
            "off", "minimal", "low", "medium", "high", "xhigh", "max",
        ]
        .iter()
        .all(|key| match map.get(*key) {
            None => true,
            Some(value) => value.is_null() || value.is_string(),
        })
    })
}

fn validate_prompt_cache(value: &Value) -> bool {
    value.as_object().is_some_and(|obj| {
        validate_optional_positive_fields(obj, &["short", "long"])
    })
}

fn validate_sampling_params(value: &Value) -> bool {
    value.is_object()
}

fn validate_sampling_params_by_thinking_level(value: &Value) -> bool {
    value.as_object().is_some_and(|obj| {
        [
            "off", "minimal", "low", "medium", "high", "xhigh", "max",
        ]
        .iter()
        .all(|key| match obj.get(*key) {
            None => true,
            Some(value) => validate_sampling_params(value),
        })
    })
}

fn validate_cost_rates(obj: &serde_json::Map<String, Value>) -> bool {
    ["input", "output", "cacheRead", "cacheWrite"]
        .iter()
        .all(|key| obj.get(*key).is_some_and(is_number))
}

fn validate_cost_tiers(obj: &serde_json::Map<String, Value>) -> bool {
    match obj.get("tiers") {
        None => true,
        Some(tiers) => tiers.as_array().is_some_and(|items| {
            items.iter().all(|tier| {
                tier.as_object().is_some_and(|tier_obj| {
                    validate_cost_rates(tier_obj)
                        && tier_obj.get("inputTokensAbove").is_some_and(is_number)
                })
            })
        }),
    }
}

fn validate_model_cost(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|obj| validate_cost_rates(obj) && validate_cost_tiers(obj))
}

fn validate_partial_model_cost(value: &Value) -> bool {
    value.as_object().is_some_and(|obj| {
        ["input", "output", "cacheRead", "cacheWrite"]
            .iter()
            .all(|key| obj.get(*key).is_none_or(is_number))
            && validate_cost_tiers(obj)
    })
}

fn validate_input_limits(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    if let Some(max_request_bytes) = obj.get("maxRequestBytes") {
        if !is_integer_in_range(max_request_bytes, 1.0, f64::INFINITY) {
            return false;
        }
    }
    let Some(images) = obj.get("images") else {
        return true;
    };
    let Some(images_obj) = images.as_object() else {
        return false;
    };
    for key in ["maxPerMessage", "maxPerRequest"] {
        if let Some(value) = images_obj.get(key) {
            if !is_integer_in_range(value, 1.0, f64::INFINITY) {
                return false;
            }
        }
    }
    let Some(resize) = images_obj.get("resize") else {
        return true;
    };
    let Some(resize_obj) = resize.as_object() else {
        return false;
    };
    for key in ["maxWidth", "maxHeight", "maxBytes"] {
        if let Some(value) = resize_obj.get(key) {
            if !is_integer_in_range(value, 1.0, f64::INFINITY) {
                return false;
            }
        }
    }
    resize_obj
        .get("jpegQuality")
        .is_none_or(|value| is_integer_in_range(value, 1.0, 100.0))
}

fn validate_session_affinity_format(value: &Value) -> bool {
    matches!(
        value.as_str(),
        Some("openai") | Some("openai-nosession") | Some("openrouter")
    )
}

fn validate_max_tokens_field(value: &Value) -> bool {
    matches!(
        value.as_str(),
        Some("max_completion_tokens") | Some("max_tokens")
    )
}

fn validate_thinking_format(value: &Value) -> bool {
    matches!(
        value.as_str(),
        Some("openai")
            | Some("openrouter")
            | Some("deepseek")
            | Some("ant-ling")
            | Some("together")
            | Some("baseten")
            | Some("zai")
            | Some("qwen")
            | Some("chat-template")
            | Some("qwen-chat-template")
            | Some("string-thinking")
    )
}

fn validate_thinking_token_budget_field(value: &Value) -> bool {
    matches!(
        value.as_str(),
        Some("thinking_token_budget") | Some("thinking_budget") | Some("thinking_budget_tokens")
    )
}

fn validate_image_input(value: &Value) -> bool {
    matches!(
        value.as_str(),
        Some("assets") | Some("images") | Some("state-image-urls")
    )
}

fn validate_string_array(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(Value::is_string))
}

/// Upstream `ChatTemplateKwargValueSchema`: a scalar, or an object whose required
/// `$var` selects one of Pi's thinking values.
fn validate_chat_template_kwarg_value(value: &Value) -> bool {
    match value {
        Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null => true,
        Value::Object(obj) => {
            matches!(
                obj.get("$var").and_then(Value::as_str),
                Some("thinking.enabled") | Some("thinking.effort") | Some("thinking.budget")
            ) && obj.get("omitWhenOff").is_none_or(Value::is_boolean)
        }
        _ => false,
    }
}

fn validate_string_record(value: &Value, validate: fn(&Value) -> bool) -> bool {
    value
        .as_object()
        .is_some_and(|entries| entries.values().all(validate))
}

fn validate_percentile_cutoffs(value: &Value) -> bool {
    value.as_object().is_some_and(|obj| {
        ["p50", "p75", "p90", "p99"]
            .iter()
            .all(|key| obj.get(*key).is_none_or(Value::is_number))
    })
}

/// Upstream `OpenRouterRoutingSchema`. Extra keys are tolerated like the published
/// schema's open objects.
fn validate_open_router_routing(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    for key in [
        "allow_fallbacks",
        "require_parameters",
        "zdr",
        "enforce_distillable_text",
    ] {
        if obj.get(key).is_some_and(|value| !value.is_boolean()) {
            return false;
        }
    }
    if let Some(data_collection) = obj.get("data_collection") {
        if !matches!(data_collection.as_str(), Some("deny") | Some("allow")) {
            return false;
        }
    }
    for key in ["order", "only", "ignore", "quantizations"] {
        if obj
            .get(key)
            .is_some_and(|value| !validate_string_array(value))
        {
            return false;
        }
    }
    if let Some(sort) = obj.get("sort") {
        let valid = sort.is_string()
            || sort.as_object().is_some_and(|sort_obj| {
                sort_obj.get("by").is_none_or(Value::is_string)
                    && sort_obj
                        .get("partition")
                        .is_none_or(|value| value.is_string() || value.is_null())
            });
        if !valid {
            return false;
        }
    }
    if let Some(max_price) = obj.get("max_price") {
        let Some(max_price_obj) = max_price.as_object() else {
            return false;
        };
        for key in ["prompt", "completion", "image", "audio", "request"] {
            if max_price_obj
                .get(key)
                .is_some_and(|value| !(value.is_number() || value.is_string()))
            {
                return false;
            }
        }
    }
    for key in ["preferred_min_throughput", "preferred_max_latency"] {
        if let Some(value) = obj.get(key) {
            if !(value.is_number() || validate_percentile_cutoffs(value)) {
                return false;
            }
        }
    }
    true
}

fn validate_vercel_gateway_routing(value: &Value) -> bool {
    value.as_object().is_some_and(|obj| {
        ["only", "order"]
            .iter()
            .all(|key| obj.get(*key).is_none_or(validate_string_array))
    })
}

/// Upstream `AnthropicAllowedFallbackModelSchema`: at most three entries, each with
/// a non-empty provider/model and full `ModelCost`.
fn validate_allowed_fallback_models(value: &Value) -> bool {
    value.as_array().is_some_and(|items| {
        items.len() <= 3
            && items.iter().all(|item| {
                item.as_object().is_some_and(|obj| {
                    obj.get("provider").is_some_and(is_non_empty_string)
                        && obj.get("model").is_some_and(is_non_empty_string)
                        && obj.get("cost").is_some_and(validate_model_cost)
                })
            })
    })
}

/// Upstream 1.4.0 `ProviderCompatSchema`: a superset of every API-specific compat
/// schema (including `SystemOneCompat`) with `additionalProperties: true`. Known keys
/// are type-checked; unknown keys pass through as the published schema allows.
fn validate_provider_compat(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    for key in [
        "supportsStore",
        "supportsDeveloperRole",
        "supportsReasoningEffort",
        "supportsUsageInStreaming",
        "supportsFinishReason",
        "requiresToolResultName",
        "requiresAssistantAfterToolResult",
        "requiresThinkingAsText",
        "requiresReasoningContentOnAssistantMessages",
        "zaiToolStream",
        "supportsThinkingTokenBudget",
        "supportsOpenAIGrammarTools",
        "supportsMidConvoSystemMessages",
        "supportsMidConvoToolAdditions",
        "supportsStrictMode",
        "sendSessionAffinityHeaders",
        "supportsLongCacheRetention",
        "supportsAdditionalTools",
        "supportsToolSearch",
        "supportsExplicitPromptCacheMode",
        "supportsMidConvoEffort",
        "supportsMaxOutputTokens",
        "supportsEagerToolInputStreaming",
        "supportsCacheControlOnTools",
        "supportsTemperature",
        "forceAdaptiveThinking",
        "allowEmptySignature",
        "supportsStrictTools",
        "supportsMidConvoToolChanges",
        "sendImageOptInHeader",
    ] {
        if obj.get(key).is_some_and(|value| !value.is_boolean()) {
            return false;
        }
    }
    obj.get("maxTokensField")
        .is_none_or(validate_max_tokens_field)
        && obj.get("thinkingFormat").is_none_or(validate_thinking_format)
        && obj
            .get("thinkingTokenBudgetField")
            .is_none_or(validate_thinking_token_budget_field)
        && obj
            .get("cacheControlFormat")
            .is_none_or(|value| value.as_str() == Some("anthropic"))
        && obj
            .get("sessionAffinityFormat")
            .is_none_or(validate_session_affinity_format)
        && obj.get("imageInput").is_none_or(validate_image_input)
        && obj.get("vllmPriority").is_none_or(Value::is_number)
        && obj
            .get("chatTemplateKwargs")
            .is_none_or(|value| validate_string_record(value, validate_chat_template_kwarg_value))
        && obj
            .get("chatTemplateArgs")
            .is_none_or(|value| validate_string_record(value, validate_chat_template_kwarg_value))
        && obj
            .get("openRouterRouting")
            .is_none_or(validate_open_router_routing)
        && obj
            .get("vercelGatewayRouting")
            .is_none_or(validate_vercel_gateway_routing)
        && obj
            .get("allowedFallbackModels")
            .is_none_or(validate_allowed_fallback_models)
}

fn validate_model_definition_fields(obj: &serde_json::Map<String, Value>) -> bool {
    obj.get("id").is_some_and(is_non_empty_string)
        && optional_min_string_fields(obj, &["name", "baseUrl", "api"])
        && obj
            .get("input")
            .is_none_or(validate_input_modalities)
        && obj.get("inputLimits").is_none_or(validate_input_limits)
        && obj.get("cost").is_none_or(validate_model_cost)
        && obj.get("headers").is_none_or(validate_headers)
}

fn validate_model_definition(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    validate_model_definition_fields(obj)
        && optional_boolean_fields(obj, &["reasoning"])
        && obj
            .get("thinkingLevelMap")
            .is_none_or(validate_thinking_level_map)
        && obj.get("promptCache").is_none_or(validate_prompt_cache)
        && validate_optional_positive_fields(obj, &["contextWindow", "maxTokens"])
        && obj
            .get("samplingParams")
            .is_none_or(validate_sampling_params)
        && obj
            .get("samplingParamsByThinkingLevel")
            .is_none_or(validate_sampling_params_by_thinking_level)
        && obj.get("compat").is_none_or(validate_provider_compat)
}

fn validate_override_common(obj: &serde_json::Map<String, Value>) -> bool {
    optional_min_string_fields(obj, &["name"])
        && obj
            .get("input")
            .is_none_or(validate_input_modalities)
        && obj.get("inputLimits").is_none_or(validate_input_limits)
        && obj
            .get("cost")
            .is_none_or(validate_partial_model_cost)
        && obj.get("headers").is_none_or(validate_headers)
}

fn validate_model_override(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    validate_override_common(obj)
        && optional_boolean_fields(obj, &["reasoning"])
        && obj
            .get("thinkingLevelMap")
            .is_none_or(validate_thinking_level_map)
        && obj.get("promptCache").is_none_or(validate_prompt_cache)
        && validate_optional_positive_fields(obj, &["contextWindow", "maxTokens"])
        && obj
            .get("samplingParams")
            .is_none_or(validate_sampling_params)
        && obj
            .get("samplingParamsByThinkingLevel")
            .is_none_or(validate_sampling_params_by_thinking_level)
        && obj.get("compat").is_none_or(validate_provider_compat)
}

fn validate_override_map(value: &Value, validate: fn(&Value) -> bool) -> bool {
    value
        .as_object()
        .is_some_and(|map| map.values().all(validate))
}

fn validate_provider_config(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    if !optional_min_string_fields(obj, &["name", "baseUrl", "apiKey", "api"]) {
        return false;
    }
    if let Some(oauth) = obj.get("oauth") {
        if oauth.as_str() != Some("radius") {
            return false;
        }
    }
    if !optional_boolean_fields(obj, &["authHeader"]) {
        return false;
    }
    if !obj.get("headers").is_none_or(validate_headers)
        || !obj.get("compat").is_none_or(validate_provider_compat)
    {
        return false;
    }
    if let Some(models) = obj.get("models") {
        if !models
            .as_array()
            .is_some_and(|entries| entries.iter().all(validate_model_definition))
        {
            return false;
        }
    }
    obj.get("modelOverrides")
        .is_none_or(|overrides| validate_override_map(overrides, validate_model_override))
}

/// Upstream `ModelConfig.load` validates the entire parsed document against
/// its schema and fails closed to an empty provider map on any error, so a
/// malformed sibling or field cannot partially count as configured or merge.
fn validate_models_config(value: &Value) -> bool {
    let Some(root) = value.as_object() else {
        return false;
    };
    if let Some(schema) = root.get("$schema") {
        if !schema.is_string() {
            return false;
        }
    }
    root.get("providers")
        .and_then(Value::as_object)
        .is_some_and(|providers| providers.values().all(validate_provider_config))
}

/// Upstream `ModelConfig.load` parses models.json as BOM-prefixed JSON with
/// line comments and trailing commas, then validates it against the schema;
/// malformed or invalid content fails closed to an empty config.
fn parse_models_json(text: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(&strip_json_comments(strip_bom(text))).ok()?;
    validate_models_config(&value).then_some(value)
}

pub(crate) fn read_models_json(agent_dir: &std::path::Path) -> Value {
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

pub(crate) fn configured_provider_api_key_present(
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

fn opencode_env_configured(env_value: &dyn Fn(&str) -> Option<String>) -> bool {
    env_value("OPENCODE_API_KEY").is_some_and(|value| !value.trim().is_empty())
}

/// Effective `models.json` provider auth shape from Pi 1.4.0
/// `composeModelProvider`. A composition failure leaves the built-in provider,
/// whose API-key handler is always present. A Radius OAuth overlay replaces
/// that built-in auth and only has an API-key handler when it supplies `apiKey`.
#[derive(Clone, Debug, Default)]
struct OpenCodeProviderAuth {
    overlay: bool,
    radius_oauth: bool,
    base_url: Option<String>,
    api_key: Option<String>,
    api_key_handler: bool,
}

fn models_opencode_provider(agent_dir: &std::path::Path) -> OpenCodeProviderAuth {
    let builtin = OpenCodeProviderAuth {
        api_key_handler: true,
        ..Default::default()
    };
    let existing = read_models_json(agent_dir);
    let Some(provider) = existing
        .pointer("/providers/opencode")
        .and_then(Value::as_object)
    else {
        return builtin;
    };
    let radius_oauth = provider.get("oauth").and_then(Value::as_str) == Some("radius");
    let base_url = provider
        .get("baseUrl")
        .and_then(Value::as_str)
        .map(str::to_string);
    if radius_oauth && base_url.is_none() {
        return builtin;
    }
    if !radius_oauth {
        let models = provider
            .get("models")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty());
        let overrides = provider
            .get("modelOverrides")
            .and_then(Value::as_object)
            .is_some_and(|map| !map.is_empty());
        let configured_field = [
            "baseUrl",
            "headers",
            "compat",
            "apiKey",
            "oauth",
            "authHeader",
        ]
        .iter()
        .any(|key| provider.contains_key(*key));
        if !models && !overrides && !configured_field {
            return builtin;
        }
    }
    let api_key = provider
        .get("apiKey")
        .and_then(Value::as_str)
        .map(str::to_string);
    OpenCodeProviderAuth {
        overlay: true,
        radius_oauth,
        base_url,
        api_key_handler: !radius_oauth || api_key.is_some(),
        api_key,
    }
}

fn configured_auth_without_provider_credential(
    provider: &OpenCodeProviderAuth,
    env_value: &dyn Fn(&str) -> Option<String>,
) -> bool {
    match &provider.api_key {
        Some(api_key) => configured_provider_api_key_present(api_key, env_value),
        None if provider.api_key_handler => opencode_env_configured(env_value),
        None => false,
    }
}

/// Upstream `composeApiKeyAuth.check` without a stored credential: a
/// `models.json` `apiKey` owns the provider, so a missing referenced variable
/// does not fall back to `OPENCODE_API_KEY`; only an absent key does.
#[cfg(test)]
fn configured_auth_without_credential(
    agent_dir: &std::path::Path,
    env_value: &dyn Fn(&str) -> Option<String>,
) -> bool {
    configured_auth_without_provider_credential(&models_opencode_provider(agent_dir), env_value)
}

/// Match upstream `runtime.hasConfiguredAuth("opencode")`, which is the Pi
/// 1.4.0 `checkAuth` result rather than key presence:
/// - a stored `oauth` credential only counts when the provider composes an
///   OAuth flow (opencode itself has none; `models.json` `oauth: "radius"` adds
///   one) and never falls back to the environment;
/// - any other stored credential counts by its own `key` (resolving `$NAME`
///   references) and otherwise by `OPENCODE_API_KEY`;
/// - with no stored credential, a `models.json` `apiKey` is authoritative, else
///   the built-in `OPENCODE_API_KEY` lookup applies.
fn opencode_configured_auth_present_with_environment(
    agent_dir: &std::path::Path,
    env_value: &dyn Fn(&str) -> Option<String>,
    command_environment: Option<&[(String, String)]>,
) -> bool {
    let provider = models_opencode_provider(agent_dir);
    match read_stored_auth(agent_dir, "opencode") {
        StoredAuthRead::Invalid => false,
        StoredAuthRead::Missing => {
            configured_auth_without_provider_credential(&provider, env_value)
        }
        StoredAuthRead::Credential(credential) => {
            if !credential_is_truthy(&credential) {
                return configured_auth_without_provider_credential(&provider, env_value);
            }
            match credential.get("type").and_then(Value::as_str) {
                Some("oauth") => {
                    if !provider.radius_oauth || !oauth_credential_shape_valid(&credential) {
                        return false;
                    }
                    let oauth_token_url = provider
                        .base_url
                        .as_deref()
                        .and_then(radius_oauth_token_url);
                    resolve_stored_oauth_credential(
                        agent_dir,
                        "opencode",
                        oauth_token_url.as_deref(),
                        now_ms(),
                        None,
                    )
                    .is_some_and(|credential| !credential.access.is_empty())
                }
                Some("api_key") => stored_api_key_configured(
                    &credential,
                    &provider,
                    env_value,
                    command_environment,
                ),
                _ => {
                    if provider.overlay && provider.api_key_handler {
                        configured_auth_without_provider_credential(&provider, env_value)
                    } else {
                        false
                    }
                }
            }
        }
    }
}

fn opencode_configured_auth_present(
    agent_dir: &std::path::Path,
    env_value: &dyn Fn(&str) -> Option<String>,
) -> bool {
    opencode_configured_auth_present_with_environment(agent_dir, env_value, None)
}

const BUILTIN_OPENCODE_CHAT_APIS: [&str; 4] = [
    "anthropic-messages",
    "google-generative-ai",
    "openai-responses",
    "openai-completions",
];

/// Pi 1.4.0 built-in OpenCode chat models span all four protocol flavors with
/// these base URLs. `findModelDefaults` falls back to an openai-completions
/// chat model when no id/api match exists.
fn builtin_chat_default_base_url(api: &str) -> &'static str {
    if api == "anthropic-messages" {
        "https://opencode.ai/inference"
    } else {
        "https://opencode.ai/inference/v1"
    }
}

fn route_outside_allowlist(api: &str, base_url: &str) -> bool {
    match base_urls(api) {
        Some(allowed) => !allowed.contains(&base_url),
        None => true,
    }
}

/// Match upstream's `runtime.getModels("opencode")` guard with the exact Pi
/// 1.4.0 composition semantics:
/// - provider `baseUrl` applies to every built-in chat model, which together
///   cover all four protocol flavors;
/// - provider `api` is only a default for custom `models` entries, never for
///   the built-in models;
/// - custom models resolve missing `api`/`baseUrl` through earlier custom
///   models and built-in chat defaults;
/// - `modelOverrides` entries cannot change `api`/`baseUrl` in 1.4.0 and
///   unmatched override ids do not create models.
fn provider_route_outside_allowlist(provider: Option<&Value>) -> bool {
    let Some(provider) = provider.and_then(Value::as_object) else {
        return false;
    };
    let provider_api = provider.get("api").and_then(Value::as_str);
    let provider_base_url = provider.get("baseUrl").and_then(Value::as_str);
    let radius_oauth = provider.get("oauth").and_then(Value::as_str) == Some("radius");
    // `applyModelsJson` rejects oauth without baseUrl; `composeProvider` then
    // falls back to the built-in provider, whose chat routes are all allowed.
    if radius_oauth && provider_base_url.is_none() {
        return false;
    }
    if !radius_oauth {
        if let Some(base_url) = provider_base_url {
            if BUILTIN_OPENCODE_CHAT_APIS
                .iter()
                .any(|api| route_outside_allowlist(api, base_url))
            {
                return true;
            }
        }
    }
    let Some(definitions) = provider.get("models").and_then(Value::as_array) else {
        return false;
    };
    let mut custom_routes: Vec<(String, String, String)> = Vec::new();
    for definition in definitions {
        let Some(definition) = definition.as_object() else {
            continue;
        };
        let Some(id) = definition.get("id").and_then(Value::as_str) else {
            continue;
        };
        let definition_api = definition.get("api").and_then(Value::as_str);
        let definition_base_url = definition.get("baseUrl").and_then(Value::as_str);
        let wanted_api = definition_api.or(provider_api);
        let (default_api, default_base_url) = custom_routes
            .iter()
            .find(|(existing_id, _, _)| existing_id == id)
            .map(|(_, api, base_url)| (api.clone(), base_url.clone()))
            .unwrap_or_else(|| {
                let api = wanted_api
                    .filter(|api| base_urls(api).is_some())
                    .unwrap_or("openai-completions");
                (
                    api.to_string(),
                    builtin_chat_default_base_url(api).to_string(),
                )
            });
        let effective_api = wanted_api.unwrap_or(default_api.as_str());
        let effective_base_url = definition_base_url
            .or(provider_base_url)
            .unwrap_or(default_base_url.as_str());
        if route_outside_allowlist(effective_api, effective_base_url) {
            return true;
        }
        if let Some(existing) = custom_routes
            .iter_mut()
            .find(|(existing_id, _, _)| existing_id == id)
        {
            *existing = (
                id.to_string(),
                effective_api.to_string(),
                effective_base_url.to_string(),
            );
        } else {
            custom_routes.push((
                id.to_string(),
                effective_api.to_string(),
                effective_base_url.to_string(),
            ));
        }
    }
    false
}

pub(crate) fn write_atomic(path: &std::path::Path, content: &str, file: &str) -> Result<(), WsErr> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, content).map_err(|e| err(format!("{file} write: {e}")))?;
    std::fs::rename(&tmp, path).map_err(|e| err(format!("{file} rename: {e}")))?;
    Ok(())
}

const MODELS_STORE_FILE: &str = "models-store.json";

/// Pi 1.4.0 `FileModelsStore`: a provider-id map of persisted catalog entries.
/// Malformed content fails closed like the SDK's parse-inside-lock error, so
/// another writer's file is never rewritten from an empty document.
pub(crate) fn read_models_store(agent_dir: &std::path::Path) -> Option<Value> {
    let text = std::fs::read_to_string(agent_dir.join(MODELS_STORE_FILE)).ok()?;
    let value: Value = serde_json::from_str(strip_bom(&text)).ok()?;
    value.is_object().then_some(value)
}

fn published_catalog_entries(store: Option<&Value>) -> Vec<Value> {
    store
        .and_then(|store| store.pointer("/opencode/models"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// An entry written by a previous refresh is exactly equal to the catalog entry
/// published then, so it is replaced wholesale and a retired model disappears.
/// Anything else is user-authored (including an edited entry that reuses a
/// catalog id) and stays authoritative across refreshes.
fn is_published_catalog_entry(model: &Value, published: &[Value]) -> bool {
    published.iter().any(|entry| entry == model)
}

/// Publish the refreshed catalog to `<agentDir>/models-store.json` in the exact
/// Pi 1.4.0 `FileModelsStore` shape: `{ "<provider>": { models, checkedAt,
/// lastModified } }`. Other providers' entries are preserved, and the file is
/// the same one the CLI restores its provider overlay from on the next start.
fn persist_models_store(agent_dir: &std::path::Path, models: &[Value]) {
    let path = agent_dir.join(MODELS_STORE_FILE);
    let mut root = match read_models_store(agent_dir) {
        Some(root) => root,
        None if path.exists() => return,
        None => json!({}),
    };
    let Some(root) = root.as_object_mut() else {
        return;
    };
    root.insert(
        "opencode".to_string(),
        json!({
            "models": models,
            "checkedAt": now_ms(),
            "lastModified": now_ms(),
        }),
    );
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let serialized = serde_json::to_string_pretty(&root).unwrap_or_default();
    let _ = write_atomic(&path, &serialized, MODELS_STORE_FILE);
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
    if provider_route_outside_allowlist(provider) {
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

    // Merge: catalog entries published by the previous refresh are replaced
    // wholesale, user-defined per-id entries win, and the catalog fills the rest.
    let models_store = read_models_store(agent_dir);
    let published = published_catalog_entries(models_store.as_ref());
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
    // Only entries this harness did not publish are user-authored.
    let mut merged: Vec<Value> = oc_obj
        .get("models")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|model| !is_published_catalog_entry(model, &published))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let user_ids: std::collections::HashSet<String> = merged
        .iter()
        .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    for model in &models {
        let dominated = model
            .get("id")
            .and_then(Value::as_str)
            .map(|id| user_ids.contains(id))
            .unwrap_or(false);
        if !dominated {
            merged.push(model.clone());
        }
    }
    oc_obj.insert("models".to_string(), Value::Array(merged));
    if let Some(parent) = models_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let serialized = serde_json::to_string_pretty(&root).unwrap_or_default();
    let _ = write_atomic(&models_path, &serialized, "models.json");
    persist_models_store(agent_dir, &models);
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
    let auth_present = opencode_configured_auth_present_with_environment(
        agent_dir,
        &env_value,
        Some(environment),
    );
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
    crate::pi_crowllm_catalog::refresh_pi_crowllm_catalog_for_environment(
        &agent_dir,
        &environment,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    // PUBLIC_CATALOG is process-global; serialize tests that seed it and clear
    // it afterward so one test's catalog cannot leak into another's refresh.
    static CATALOG_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct CatalogTestGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl Drop for CatalogTestGuard {
        fn drop(&mut self) {
            if let Ok(mut cache) = PUBLIC_CATALOG.lock() {
                *cache = None;
            }
        }
    }

    fn lock_catalog() -> CatalogTestGuard {
        CatalogTestGuard {
            _lock: CATALOG_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner()),
        }
    }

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
    fn openai_base_url_allowlist_matches_pi_1_4_0() {
        let inventory = json!({"data": [{"id": "m"}]});
        for api in ["openai-responses", "openai-completions"] {
            let mut model = valid_model("m");
            model["api"] = json!(api);
            model["baseUrl"] = json!("https://opencode.ai/inference/v1");
            let catalog = json!({"m": model.clone()});
            assert!(parse_pi_opencode_catalog(&catalog, &inventory).is_ok());

            model["baseUrl"] = json!("https://opencode.ai/inference");
            let catalog = json!({"m": model});
            assert!(parse_pi_opencode_catalog(&catalog, &inventory).is_err());
        }
        let mut anthropic = valid_model("m");
        anthropic["api"] = json!("anthropic-messages");
        anthropic["baseUrl"] = json!("https://opencode.ai/inference");
        assert!(
            parse_pi_opencode_catalog(&json!({"m": anthropic}), &inventory).is_ok()
        );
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
        let _catalog = lock_catalog();
        let dir = std::env::temp_dir().join(format!("pi-catalog-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "api_key", "key": "redacted"}}"#,
        )
        .unwrap();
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
        let _catalog = lock_catalog();
        let dir =
            std::env::temp_dir().join(format!("pi-catalog-test-foreign-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "api_key", "key": "redacted"}}"#,
        )
        .unwrap();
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
    fn foreign_provider_and_custom_routes_skip_refresh() {
        let _catalog = lock_catalog();
        let cases = [
            r#"{"providers": {"opencode": {"models": [{"id": "custom", "api": "unsupported-protocol", "baseUrl": "https://opencode.ai/zen/v1"}]}}}"#,
            r#"{"providers": {"opencode": {"models": [{"id": "custom", "api": "unsupported-protocol"}]}}}"#,
            r#"{"providers": {"opencode": {"models": [{"id": "custom", "baseUrl": "https://custom.example/v1"}]}}}"#,
            r#"{"providers": {"opencode": {"baseUrl": "https://custom.example/v1"}}}"#,
            r#"{"providers": {"opencode": {"api": "openai-completions", "baseUrl": "https://custom.example/v1", "models": [{"id": "custom", "name": "Custom", "reasoning": false, "input": ["text"], "contextWindow": 8000, "maxTokens": 1000}]}}}"#,
            r#"{"providers": {"opencode": {"api": "openai-responses", "baseUrl": "https://opencode.ai/inference/openai/v1", "models": [{"id": "user-model", "name": "Custom", "reasoning": false, "input": ["text"], "contextWindow": 8000, "maxTokens": 1000}]}}}"#,
        ];
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-effective-foreign-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "api_key", "key": "redacted"}}"#,
        )
        .unwrap();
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
    fn provider_baseurl_overrides_builtin_routes_even_without_an_api() {
        let _catalog = lock_catalog();
        let cases = [
            r#"{"providers": {"opencode": {"baseUrl": "https://custom.example/v1"}}}"#,
            r#"{"providers": {"opencode": {"baseUrl": "https://opencode.ai/zen/v1"}}}"#,
        ];
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-provider-baseurl-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "api_key", "key": "redacted"}}"#,
        )
        .unwrap();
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
    fn allowed_provider_api_default_still_merges_catalog() {
        let _catalog = lock_catalog();
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-effective-allowed-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "api_key", "key": "redacted"}}"#,
        )
        .unwrap();
        let original = r#"{"providers": {"opencode": {"api": "openai-responses", "models": [{"id": "user-model", "name": "Custom", "reasoning": false, "input": ["text"], "contextWindow": 8000, "maxTokens": 1000}]}}}"#;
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
        assert_eq!(
            written.pointer("/providers/opencode/api"),
            Some(&json!("openai-responses"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_api_alone_does_not_skip_refresh() {
        let _catalog = lock_catalog();
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-provider-api-only-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "api_key", "key": "redacted"}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("models.json"),
            r#"{"providers": {"opencode": {"api": "unsupported-protocol"}}}"#,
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
        assert!(
            written
                .pointer("/providers/opencode/models")
                .and_then(Value::as_array)
                .is_some_and(|models| models
                    .iter()
                    .any(|model| model.get("id").and_then(Value::as_str) == Some("catalog-model")))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_model_without_api_uses_builtin_route_defaults() {
        let _catalog = lock_catalog();
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-custom-defaults-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "api_key", "key": "redacted"}}"#,
        )
        .unwrap();
        let allowed_cases = [
            r#"{"providers": {"opencode": {"models": [{"id": "custom", "baseUrl": "https://opencode.ai/zen/v1"}]}}}"#,
            r#"{"providers": {"opencode": {"models": [{"id": "custom"}]}}}"#,
        ];
        if let Ok(mut c) = PUBLIC_CATALOG.lock() {
            *c = Some(Cache {
                models: vec![valid_model("catalog-model")],
                fetched_at_ms: now_ms(),
            });
        }
        for original in allowed_cases {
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
            assert_eq!(ids.iter().filter(|id| **id == "custom").count(), 1);
            assert!(ids.contains(&"catalog-model"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn model_overrides_cannot_change_effective_routes() {
        let _catalog = lock_catalog();
        let cases = [
            r#"{"providers": {"opencode": {"modelOverrides": {"custom": {"api": "unsupported-protocol", "baseUrl": "https://opencode.ai/zen/v1"}}}}}"#,
            r#"{"providers": {"opencode": {"modelOverrides": {"custom": {"api": "openai-responses", "baseUrl": "https://custom.example/v1"}}}}}"#,
            r#"{"providers": {"opencode": {"models": [{"id": "user-model", "name": "Custom", "api": "openai-responses", "baseUrl": "https://opencode.ai/inference/openai/v1", "reasoning": false, "input": ["text"], "contextWindow": 8000, "maxTokens": 1000}], "modelOverrides": {"user-model": {"baseUrl": "https://custom.example/v1"}}}}}"#,
        ];
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-override-routes-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "api_key", "key": "redacted"}}"#,
        )
        .unwrap();
        if let Ok(mut c) = PUBLIC_CATALOG.lock() {
            *c = Some(Cache {
                models: vec![valid_model("catalog-model")],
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
            assert!(ids.contains(&"catalog-model"));
            assert!(
                written
                    .pointer("/providers/opencode/modelOverrides")
                    .is_some()
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn allowed_model_overrides_still_merge_catalog() {
        let _catalog = lock_catalog();
        let cases = [
            r#"{"providers": {"opencode": {"models": [{"id": "user-model", "name": "Custom", "api": "openai-responses", "baseUrl": "https://opencode.ai/inference/openai/v1", "reasoning": false, "input": ["text"], "contextWindow": 8000, "maxTokens": 1000}], "modelOverrides": {"user-model": {"contextWindow": 16000}}}}}"#,
            r#"{"providers": {"opencode": {"modelOverrides": {"user-model": {"api": "openai-responses", "baseUrl": "https://opencode.ai/zen/v1"}}}}}"#,
        ];
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-override-allowed-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "api_key", "key": "redacted"}}"#,
        )
        .unwrap();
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
        let _catalog = lock_catalog();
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
        let _catalog = lock_catalog();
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
        let _catalog = lock_catalog();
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
        let _catalog = lock_catalog();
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
        let _catalog = lock_catalog();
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
        let _catalog = lock_catalog();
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
        let _catalog = lock_catalog();
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-jsonc-foreign-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "api_key", "key": "redacted"}}"#,
        )
        .unwrap();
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
        let _catalog = lock_catalog();
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-malformed-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let malformed = r#"{"providers":{"opencode":{"apiKey":"synthetic-key""#;
        std::fs::write(dir.join("models.json"), malformed).unwrap();
        assert!(!configured_auth_without_credential(&dir, &|_| None));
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

    #[test]
    fn invalid_models_json_schema_fails_closed_for_auth_and_merge() {
        let _catalog = lock_catalog();
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-schema-auth-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let invalid =
            r#"{"providers":{"opencode":{"apiKey":"synthetic-key","models":[{"name":"missing-id"}]}}}"#;
        std::fs::write(dir.join("models.json"), invalid).unwrap();
        assert!(!configured_auth_without_credential(&dir, &|_| None));
        refresh_pi_opencode_catalog_for_environment(&dir, &[]);
        assert_eq!(
            std::fs::read_to_string(dir.join("models.json")).unwrap(),
            invalid
        );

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
        assert!(written.pointer("/providers/opencode/apiKey").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_sibling_provider_invalidates_whole_models_config() {
        let _catalog = lock_catalog();
        let dir = std::env::temp_dir().join(format!(
            "pi-catalog-schema-sibling-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let invalid = r#"{"providers":{"opencode":{"apiKey":"synthetic-key","models":[{"id":"invalid-shape-model","api":"openai-responses","baseUrl":"https://opencode.ai/zen/v1"}]},"broken":[]}}"#;
        std::fs::write(dir.join("models.json"), invalid).unwrap();
        assert!(!configured_auth_without_credential(&dir, &|_| None));
        refresh_pi_opencode_catalog_for_environment(&dir, &[]);
        assert_eq!(
            std::fs::read_to_string(dir.join("models.json")).unwrap(),
            invalid
        );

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
        let ids: Vec<&str> = written
            .pointer("/providers/opencode/models")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter_map(|model| model.get("id").and_then(Value::as_str))
            .collect();
        assert!(ids.contains(&"catalog-model"));
        assert!(!ids.contains(&"invalid-shape-model"));
        assert!(written.pointer("/providers/opencode/apiKey").is_none());
        assert!(written.pointer("/providers/broken").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_rejects_wrong_shaped_models_config() {
        let invalid_cases = [
            r#"[]"#,
            r#"null"#,
            r#"{}"#,
            r#"{"providers":[]}"#,
            r#"{"providers":{"opencode":[]}}"#,
            r#"{"providers":{"opencode":{"apiKey":123}}}"#,
            r#"{"providers":{"opencode":{"apiKey":""}}}"#,
            r#"{"providers":{"opencode":{"apiKey":true}}}"#,
            r#"{"providers":{"opencode":{"baseUrl":42}}}"#,
            r#"{"providers":{"opencode":{"api":""}}}"#,
            r#"{"providers":{"opencode":{"oauth":"other"}}}"#,
            r#"{"providers":{"opencode":{"authHeader":"yes"}}}"#,
            r#"{"providers":{"opencode":{"headers":{"X-Key":1}}}}"#,
            r#"{"providers":{"opencode":{"compat":[]}}}"#,
            r#"{"providers":{"opencode":{"models":{}}}}"#,
            r#"{"providers":{"opencode":{"models":[1]}}}"#,
            r#"{"providers":{"opencode":{"models":[{}]}}}"#,
            r#"{"providers":{"opencode":{"models":[{"id":""}]}}}"#,
            r#"{"providers":{"opencode":{"models":[{"id":5}]}}}"#,
            r#"{"providers":{"opencode":{"models":[{"id":"m","input":["audio"]}]}}}"#,
            r#"{"providers":{"opencode":{"models":[{"id":"m","input":"text"}]}}}"#,
            r#"{"providers":{"opencode":{"models":[{"id":"m","contextWindow":0}]}}}"#,
            r#"{"providers":{"opencode":{"models":[{"id":"m","maxTokens":"100"}]}}}"#,
            r#"{"providers":{"opencode":{"models":[{"id":"m","reasoning":1}]}}}"#,
            r#"{"providers":{"opencode":{"models":[{"id":"m","cost":{"input":1,"output":1,"cacheRead":1}}]}}}"#,
            r#"{"providers":{"opencode":{"models":[{"id":"m","cost":{"input":"1","output":1,"cacheRead":1,"cacheWrite":1}}]}}}"#,
            r#"{"providers":{"opencode":{"models":[{"id":"m","cost":{"input":1,"output":1,"cacheRead":1,"cacheWrite":1,"tiers":[{}]}}]}}}"#,
            r#"{"providers":{"opencode":{"models":[{"id":"m","headers":{"X-Key":1}}]}}}"#,
            r#"{"providers":{"opencode":{"models":[{"id":"m","type":"image","contextWindow":0}]}}}"#,
            r#"{"providers":{"opencode":{"models":[{"id":"m","type":"classifier","reasoning":"yes"}]}}}"#,
            r#"{"providers":{"opencode":{"models":[{"id":"m","inputLimits":{"maxRequestBytes":0}}]}}}"#,
            r#"{"providers":{"opencode":{"modelOverrides":[]}}}"#,
            r#"{"providers":{"opencode":{"modelOverrides":{"m":1}}}}"#,
            r#"{"providers":{"opencode":{"modelOverrides":{"m":{"contextWindow":0}}}}}"#,
            r#"{"providers":{"opencode":{"modelOverrides":{"m":{"headers":{"X":1}}}}}}"#,
            r#"{"providers":{"opencode":{"compat":{"supportsStore":"yes"}}}}"#,
            r#"{"providers":{"opencode":{"compat":{"maxTokensField":"bogus"}}}}"#,
            r#"{"providers":{"opencode":{"compat":{"thinkingFormat":"bogus"}}}}"#,
            r#"{"providers":{"opencode":{"compat":{"thinkingTokenBudgetField":"bogus"}}}}"#,
            r#"{"providers":{"opencode":{"compat":{"cacheControlFormat":"openai"}}}}"#,
            r#"{"providers":{"opencode":{"compat":{"sessionAffinityFormat":"bogus"}}}}"#,
            r#"{"providers":{"opencode":{"compat":{"imageInput":"bogus"}}}}"#,
            r#"{"providers":{"opencode":{"compat":{"vllmPriority":"1"}}}}"#,
            r#"{"providers":{"opencode":{"compat":{"chatTemplateKwargs":{"a":{"omitWhenOff":true}}}}}}"#,
            r#"{"providers":{"opencode":{"compat":{"chatTemplateKwargs":{"a":{"$var":"bogus"}}}}}}"#,
            r#"{"providers":{"opencode":{"compat":{"chatTemplateArgs":{"a":{"$var":"thinking.enabled","omitWhenOff":"yes"}}}}}}"#,
            r#"{"providers":{"opencode":{"compat":{"openRouterRouting":{"allow_fallbacks":"yes"}}}}}"#,
            r#"{"providers":{"opencode":{"compat":{"openRouterRouting":{"order":[1]}}}}}"#,
            r#"{"providers":{"opencode":{"compat":{"openRouterRouting":{"sort":{"by":1}}}}}}"#,
            r#"{"providers":{"opencode":{"compat":{"openRouterRouting":{"max_price":{"prompt":true}}}}}}"#,
            r#"{"providers":{"opencode":{"compat":{"openRouterRouting":{"preferred_min_throughput":{"p50":"x"}}}}}}"#,
            r#"{"providers":{"opencode":{"compat":{"vercelGatewayRouting":{"only":[1]}}}}}"#,
            r#"{"providers":{"opencode":{"compat":{"allowedFallbackModels":[{"provider":"p","model":"m"}]}}}}"#,
            r#"{"providers":{"opencode":{"compat":{"allowedFallbackModels":[{"provider":"","model":"m","cost":{"input":1,"output":1,"cacheRead":1,"cacheWrite":1}}]}}}}"#,
            r#"{"providers":{"opencode":{"compat":{"allowedFallbackModels":[{"provider":"a","model":"a","cost":{"input":1,"output":1,"cacheRead":1,"cacheWrite":1}},{"provider":"b","model":"b","cost":{"input":1,"output":1,"cacheRead":1,"cacheWrite":1}},{"provider":"c","model":"c","cost":{"input":1,"output":1,"cacheRead":1,"cacheWrite":1}},{"provider":"d","model":"d","cost":{"input":1,"output":1,"cacheRead":1,"cacheWrite":1}}]}}}}"#,
            r#"{"providers":{"opencode":{"models":[{"id":"m","compat":{"supportsStore":"yes"}}]}}}"#,
            r#"{"providers":{"opencode":{"modelOverrides":{"m":{"compat":{"supportsStore":"yes"}}}}}}"#,
        ];
        for case in invalid_cases {
            assert!(
                parse_models_json(case).is_none(),
                "expected schema rejection for {case}"
            );
        }
    }

    #[test]
    fn schema_accepts_valid_catalog_and_extension_fields() {
        let valid = r#"{
            "$schema": "https://pi.dev/schemas/models.schema.json",
            "providers": {
                "opencode": {
                    "name": "OpenCode",
                    "baseUrl": "https://opencode.ai/zen/v1",
                    "apiKey": "${OPENCODE_KEY}",
                    "api": "openai-responses",
                    "headers": {"X-Test": "$VALUE"},
                    "authHeader": true,
                    "compat": {
                        "supportsStore": false,
                        "supportsDeveloperRole": true,
                        "maxTokensField": "max_completion_tokens",
                        "thinkingFormat": "deepseek",
                        "thinkingTokenBudgetField": "thinking_budget",
                        "cacheControlFormat": "anthropic",
                        "sessionAffinityFormat": "openrouter",
                        "imageInput": "assets",
                        "vllmPriority": -1,
                        "chatTemplateKwargs": {"enable_thinking": true, "budget": {"$var": "thinking.budget", "omitWhenOff": true}},
                        "openRouterRouting": {
                            "allow_fallbacks": true,
                            "data_collection": "deny",
                            "order": ["anthropic"],
                            "sort": {"by": "price", "partition": "model"},
                            "max_price": {"prompt": 1, "completion": "2"},
                            "preferred_min_throughput": {"p50": 10}
                        },
                        "vercelGatewayRouting": {"only": ["bedrock"]},
                        "allowedFallbackModels": [
                            {"provider": "anthropic", "model": "m", "cost": {"input": 1, "output": 1, "cacheRead": 1, "cacheWrite": 1}}
                        ],
                        "futureUnknownFlag": {"anything": true}
                    },
                    "models": [
                        {
                            "id": "chat-model",
                            "name": "Chat",
                            "reasoning": true,
                            "input": ["text", "image"],
                            "contextWindow": 128000,
                            "maxTokens": 8192,
                            "cost": {
                                "input": 1,
                                "output": 2,
                                "cacheRead": 0.5,
                                "cacheWrite": 1.5,
                                "tiers": [{"inputTokensAbove": 1000, "input": 1, "output": 2, "cacheRead": 0.5, "cacheWrite": 1.5}]
                            },
                            "inputLimits": {
                                "maxRequestBytes": 100000,
                                "images": {"maxPerMessage": 4, "resize": {"maxWidth": 2000, "jpegQuality": 80}}
                            },
                            "thinkingLevelMap": {"off": null, "high": "high"},
                            "promptCache": {"short": 300, "long": 3600},
                            "samplingParams": {"temperature": 1},
                            "samplingParamsByThinkingLevel": {"high": {"top_k": 20}},
                            "compat": {"supportsStore": false}
                        },
                        {"id": "image-model", "type": "image", "api": "openrouter-images", "output": ["image", "text"]},
                        {"id": "classifier-model", "type": "classifier", "api": "typesafe-system-one", "contextWindow": 32768, "compat": {"imageInput": "images", "sendImageOptInHeader": true}}
                    ],
                    "modelOverrides": {
                        "m": {
                            "contextWindow": 8192,
                            "baseUrl": "https://opencode.ai/zen/v1",
                            "cost": {"input": 1},
                            "headers": {"X-Test": "value"}
                        }
                    },
                    "imageModelOverrides": {"i": {"output": ["image"]}},
                    "classifierModelOverrides": {"c": {"contextWindow": 8192}}
                },
                "radius": {"oauth": "radius", "baseUrl": "https://radius.example"}
            }
        }"#;
        let parsed = parse_models_json(valid).expect("valid models config");
        assert_eq!(
            parsed.pointer("/providers/opencode/modelOverrides/m/baseUrl"),
            Some(&json!("https://opencode.ai/zen/v1"))
        );
    }

    #[test]
    fn pi_1_4_0_treats_removed_1_10_fields_as_unknown_properties() {
        let document = json!({
            "providers": {
                "opencode": {
                    "models": [
                        {"id": "m", "type": "image", "output": ["text"]},
                        {"id": "c", "type": "classifier", "contextWindow": 0.5, "cost": {"input": 1, "output": 1, "cacheRead": 1, "cacheWrite": 1, "imageOutput": "ignored"}},
                        {"id": "d", "type": "anything", "reasoning": true}
                    ],
                    "modelOverrides": {"m": {"cost": {"input": 1, "imageOutput": "ignored"}}},
                    "imageModelOverrides": "anything",
                    "classifierModelOverrides": {"c": {"contextWindow": "not-checked"}}
                }
            }
        });
        assert!(parse_models_json(&document.to_string()).is_some());
    }

    #[test]
    fn compat_objects_are_type_checked_and_keep_unknown_keys() {
        // Every 1.4.0 ProviderCompat known key with a well-typed value is accepted,
        // alongside unknown keys that upstream's additionalProperties allows.
        let valid = json!({
            "supportsStore": false,
            "supportsDeveloperRole": true,
            "supportsReasoningEffort": false,
            "supportsUsageInStreaming": true,
            "supportsFinishReason": true,
            "maxTokensField": "max_completion_tokens",
            "requiresToolResultName": false,
            "requiresAssistantAfterToolResult": false,
            "requiresNonNullAssistantContent": true,
            "requiresToolsWithToolHistory": true,
            "requiresThinkingAsText": false,
            "requiresReasoningContentOnAssistantMessages": false,
            "thinkingFormat": "qwen-chat-template",
            "chatTemplateKwargs": {"a": 1, "b": "x", "c": null, "d": {"$var": "thinking.effort"}},
            "chatTemplateArgs": {"$var": {"$var": "thinking.enabled", "omitWhenOff": true}},
            "openRouterRouting": {
                "allow_fallbacks": false,
                "require_parameters": true,
                "data_collection": "allow",
                "zdr": true,
                "enforce_distillable_text": false,
                "order": ["a"],
                "only": ["b"],
                "ignore": ["c"],
                "quantizations": ["fp16"],
                "sort": "price",
                "max_price": {"prompt": 1, "completion": "2", "image": 3, "audio": "4", "request": 5},
                "preferred_min_throughput": 10,
                "preferred_max_latency": {"p50": 1, "p99": 2}
            },
            "vercelGatewayRouting": {"only": ["a"], "order": ["b"]},
            "zaiToolStream": false,
            "thinkingTokenBudgetField": "thinking_budget_tokens",
            "supportsThinkingTokenBudget": true,
            "supportsOpenAIGrammarTools": false,
            "supportsMidConvoSystemMessages": true,
            "supportsMidConvoToolAdditions": false,
            "supportsStrictMode": true,
            "cacheControlFormat": "anthropic",
            "sendSessionAffinityHeaders": false,
            "sessionAffinityFormat": "openai-nosession",
            "promptCacheKeyMode": "disabled",
            "supportsLongCacheRetention": true,
            "vllmPriority": 5,
            "supportsAdditionalTools": false,
            "supportsToolSearch": true,
            "supportsExplicitPromptCacheMode": false,
            "supportsMidConvoEffort": true,
            "supportsMaxOutputTokens": true,
            "supportsEagerToolInputStreaming": false,
            "supportsCacheControlOnTools": true,
            "supportsTemperature": false,
            "forceAdaptiveThinking": true,
            "allowEmptySignature": false,
            "supportsStrictTools": true,
            "supportsMidConvoToolChanges": false,
            "supportsMessageThreads": true,
            "allowedFallbackModels": [
                {"provider": "a", "model": "a", "cost": {"input": 1, "output": 1, "cacheRead": 1, "cacheWrite": 1}},
                {"provider": "b", "model": "b", "cost": {"input": 1, "output": 1, "cacheRead": 1, "cacheWrite": 1, "imageOutput": 2}},
                {"provider": "c", "model": "c", "cost": {"input": 1, "output": 1, "cacheRead": 1, "cacheWrite": 1}}
            ],
            "supportsReasoningReplay": false,
            "imageInput": "state-image-urls",
            "sendImageOptInHeader": true,
            "futureUnknownFlag": {"nested": [1, 2, 3]}
        });
        assert!(validate_provider_compat(&valid));
        // Unknown-only object is an empty valid compat.
        assert!(validate_provider_compat(&json!({"futureUnknownFlag": "anything"})));
        // Keys that only exist after 1.4.0 are unknown properties, not typed fields.
        assert!(validate_provider_compat(&json!({
            "requiresNonNullAssistantContent": {"anything": true},
            "requiresToolsWithToolHistory": "not-a-bool",
            "promptCacheKeyMode": 123,
            "supportsMessageThreads": ["not", "a", "bool"],
            "supportsReasoningReplay": null
        })));
        // Cost imageOutput is not part of the 1.4.0 ModelCost schema and is ignored
        // as an unknown property, including wrong-typed values.
        assert!(validate_provider_compat(&json!({
            "allowedFallbackModels": [{
                "provider": "a",
                "model": "b",
                "cost": {"input": 1, "output": 1, "cacheRead": 1, "cacheWrite": 1, "imageOutput": "not-a-number"}
            }]
        })));

        let invalid = [
            json!({"supportsStore": "yes"}),
            json!({"maxTokensField": "other"}),
            json!({"thinkingFormat": "other"}),
            json!({"thinkingTokenBudgetField": "other"}),
            json!({"cacheControlFormat": "other"}),
            json!({"sessionAffinityFormat": "other"}),
            json!({"imageInput": "other"}),
            json!({"vllmPriority": "5"}),
            json!({"chatTemplateKwargs": {"a": {"omitWhenOff": true}}}),
            json!({"chatTemplateArgs": {"a": {"$var": "other"}}}),
            json!({"openRouterRouting": {"data_collection": "other"}}),
            json!({"openRouterRouting": {"sort": {"partition": 1}}}),
            json!({"openRouterRouting": {"max_price": {"prompt": true}}}),
            json!({"openRouterRouting": {"preferred_max_latency": {"p50": "x"}}}),
            json!({"vercelGatewayRouting": {"order": [1]}}),
            json!({"allowedFallbackModels": [{"provider": "a", "model": "a"}]}),
            json!({"allowedFallbackModels": [{"provider": "a", "model": "a", "cost": {"input": 1}}]}),
        ];
        // An empty fallback array is valid; upstream only caps the length at three.
        assert!(validate_provider_compat(&json!({"allowedFallbackModels": []})));
        for case in &invalid {
            assert!(
                !validate_provider_compat(case),
                "expected compat rejection for {case}"
            );
        }
    }

    fn temp_auth_dir(prefix: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn env_with(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        move |name: &str| map.get(name).cloned()
    }

    #[test]
    fn auth_json_credentials_match_pi_1_4_0_configured_auth() {
        let no_env = |_: &str| -> Option<String> { None };
        let dir = temp_auth_dir("pi-catalog-auth-shapes");

        assert!(!opencode_configured_auth_present(&dir, &no_env));
        std::fs::write(dir.join("auth.json"), "{}").unwrap();
        assert!(!opencode_configured_auth_present(&dir, &no_env));

        // A well-formed api_key credential owns the provider, including a
        // BOM-prefixed file like the SDK's stripBom.
        for content in [
            r#"{"opencode": {"type": "api_key", "key": "synthetic"}}"#,
            "\u{feff}{\"opencode\": {\"type\": \"api_key\", \"key\": \"synthetic\"}}",
        ] {
            std::fs::write(dir.join("auth.json"), content).unwrap();
            assert!(opencode_configured_auth_present(&dir, &no_env), "{content}");
        }

        // Empty, missing, or unresolved keys fall back to OPENCODE_API_KEY.
        for content in [
            r#"{"opencode": {"type": "api_key", "key": ""}}"#,
            r#"{"opencode": {"type": "api_key"}}"#,
            r#"{"opencode": {"type": "api_key", "key": "${PI_CATALOG_MISSING_KEY}"}}"#,
        ] {
            std::fs::write(dir.join("auth.json"), content).unwrap();
            assert!(
                !opencode_configured_auth_present(&dir, &no_env),
                "{content}"
            );
            assert!(
                opencode_configured_auth_present(
                    &dir,
                    &env_with(&[("OPENCODE_API_KEY", "synthetic")])
                ),
                "{content}"
            );
        }

        // `$NAME` references resolve through the credential env map first.
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "api_key", "key": "${PI_CATALOG_ENV_KEY}", "env": {"PI_CATALOG_ENV_KEY": "from-auth-env"}}}"#,
        )
        .unwrap();
        assert!(opencode_configured_auth_present(&dir, &no_env));

        // A stored oauth credential never falls back to the environment;
        // opencode only gains an OAuth flow through models.json radius config.
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "oauth", "access": "a", "refresh": "r", "expires": 4102444800000}}"#,
        )
        .unwrap();
        assert!(!opencode_configured_auth_present(
            &dir,
            &env_with(&[("OPENCODE_API_KEY", "synthetic")])
        ));
        std::fs::write(
            dir.join("models.json"),
            r#"{"providers": {"opencode": {"oauth": "radius", "baseUrl": "https://radius.example"}}}"#,
        )
        .unwrap();
        assert!(opencode_configured_auth_present(&dir, &no_env));

        // oauth without baseUrl fails composition, so the built-in api-key
        // provider is used and the oauth credential does not count.
        std::fs::write(
            dir.join("models.json"),
            r#"{"providers": {"opencode": {"oauth": "radius"}}}"#,
        )
        .unwrap();
        assert!(!opencode_configured_auth_present(&dir, &no_env));
        let _ = std::fs::remove_file(dir.join("models.json"));

        // Only the canonical `oauth`/`api_key` discriminators are credentials.
        // With the built-in provider, any other truthy stored value blocks the
        // environment resolver instead of counting as configured.
        let unsupported_entries = [
            r#"{"opencode": "redacted"}"#,
            r#"{"opencode": {}}"#,
            r#"{"opencode": {"type": "other"}}"#,
            r#"{"opencode": {"type": "other", "key": "x"}}"#,
            r#"{"opencode": ["x"]}"#,
        ];
        let only_opencode_env = env_with(&[("OPENCODE_API_KEY", "synthetic")]);
        for content in unsupported_entries {
            std::fs::write(dir.join("auth.json"), content).unwrap();
            assert!(
                !opencode_configured_auth_present(&dir, &no_env),
                "{content}"
            );
            assert!(
                !opencode_configured_auth_present(&dir, &only_opencode_env),
                "{content}"
            );
        }

        // An effective models.json overlay composes `composeApiKeyAuth.check`,
        // which only passes `type === "api_key"` credentials through, so those
        // other truthy entries behave like no stored credential.
        std::fs::write(
            dir.join("models.json"),
            r#"{"providers": {"opencode": {"baseUrl": "https://opencode.ai/zen/v1"}}}"#,
        )
        .unwrap();
        for content in unsupported_entries {
            std::fs::write(dir.join("auth.json"), content).unwrap();
            assert!(
                opencode_configured_auth_present(&dir, &only_opencode_env),
                "{content}"
            );
        }
        let _ = std::fs::remove_file(dir.join("models.json"));

        // JS-falsy entries are indistinguishable from no stored credential.
        for content in [r#"{"opencode": null}"#, r#"{"opencode": false}"#] {
            std::fs::write(dir.join("auth.json"), content).unwrap();
            assert!(
                !opencode_configured_auth_present(&dir, &no_env),
                "{content}"
            );
            assert!(
                opencode_configured_auth_present(
                    &dir,
                    &env_with(&[("OPENCODE_API_KEY", "synthetic")])
                ),
                "{content}"
            );
        }

        // Malformed snapshots reject the credential read and fail closed,
        // blocking both environment and models.json auth fallback.
        std::fs::write(dir.join("auth.json"), "{\"opencode\": ").unwrap();
        assert!(!opencode_configured_auth_present(&dir, &no_env));
        assert!(!opencode_configured_auth_present(
            &dir,
            &env_with(&[("OPENCODE_API_KEY", "synthetic")])
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_snapshot_tracks_revision_persists_empty_file_and_fails_closed() {
        let no_env = |_: &str| -> Option<String> { None };
        let opencode_env = env_with(&[("OPENCODE_API_KEY", "synthetic")]);
        let dir = temp_auth_dir("pi-catalog-auth-snapshot");
        let auth_path = dir.join("auth.json");

        // A missing auth.json is created as `{}` by the AuthStorage backend.
        assert!(!opencode_configured_auth_present(&dir, &no_env));
        assert_eq!(std::fs::read_to_string(&auth_path).unwrap(), "{}");

        // Revision changes invalidate the cached snapshot.
        std::fs::write(
            &auth_path,
            r#"{"opencode":{"type":"api_key","key":"synthetic"}}"#,
        )
        .unwrap();
        assert!(opencode_configured_auth_present(&dir, &no_env));

        // AuthStorage.reload preserves the last valid data, but a changed
        // Revision reload rejects in readLatestData; the configured gate fails
        // closed instead of reusing the stale credential or env fallback.
        std::fs::write(&auth_path, "{\"opencode\":").unwrap();
        assert!(!opencode_configured_auth_present(&dir, &no_env));
        assert!(!opencode_configured_auth_present(&dir, &opencode_env));

        // Valid empty content clears the credential and restores env fallback.
        std::fs::write(&auth_path, "{}").unwrap();
        assert!(!opencode_configured_auth_present(&dir, &no_env));
        assert!(opencode_configured_auth_present(&dir, &opencode_env));
        std::fs::write(&auth_path, "").unwrap();
        assert!(opencode_configured_auth_present(&dir, &opencode_env));

        // A null root throws property lookup upstream and blocks fallback;
        // other non-object roots behave like a missing provider entry.
        std::fs::write(&auth_path, "null").unwrap();
        assert!(!opencode_configured_auth_present(&dir, &opencode_env));
        std::fs::write(&auth_path, "[]").unwrap();
        assert!(opencode_configured_auth_present(&dir, &opencode_env));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_snapshot_reload_waits_for_lock_and_recovers_after_corruption() {
        let dir = temp_auth_dir("pi-catalog-auth-lock-reload");
        let auth_path = dir.join("auth.json");
        let lock_path = pi_auth_lock_path(&auth_path);

        std::fs::write(
            &auth_path,
            r#"{"opencode":{"type":"api_key","key":"before-corruption"}}"#,
        )
        .unwrap();
        assert_eq!(
            stored_auth_credential(&dir, "opencode").unwrap()["key"],
            "before-corruption"
        );

        // A corrupt reload preserves the last valid snapshot and its revision,
        // but AuthStorage.read rejects while the file stays malformed.
        std::fs::write(&auth_path, r#"{"opencode":"#).unwrap();
        assert!(stored_auth_credential(&dir, "opencode").is_none());
        {
            let snapshots = AUTH_FILE_SNAPSHOTS.lock().unwrap();
            let snapshot = snapshots.get(&auth_path).expect("cached snapshot");
            assert_eq!(snapshot.data["opencode"]["key"], "before-corruption");
            assert!(snapshot.revision.is_some());
        }

        // A repaired file with a new revision reloads normally.
        std::fs::write(
            &auth_path,
            r#"{"opencode":{"type":"api_key","key":"recovered"}}"#,
        )
        .unwrap();
        assert_eq!(
            stored_auth_credential(&dir, "opencode").unwrap()["key"],
            "recovered"
        );

        // Node's utf-8 read decodes invalid bytes with U+FFFD before parsing,
        // so a credential string with a corrupt byte still parses.
        std::fs::write(
            &auth_path,
            b"{\"opencode\":{\"type\":\"api_key\",\"key\":\"bad\xffkey\"}}",
        )
        .unwrap();
        assert_eq!(
            stored_auth_credential(&dir, "opencode").unwrap()["key"],
            "bad\u{fffd}key"
        );

        // A concurrent auth.json writer holds the cross-process lock while
        // rewriting the file. Like readLatestData's withLockAsync reload, the
        // reader must wait for the lock and then read the post-release bytes.
        std::fs::create_dir(&lock_path).unwrap();
        std::fs::write(
            &auth_path,
            r#"{"opencode":{"type":"api_key","key":"in-progress"}}"#,
        )
        .unwrap();
        let reader_dir = dir.clone();
        let reader = std::thread::spawn(move || stored_auth_credential(&reader_dir, "opencode"));
        std::thread::sleep(Duration::from_millis(50));
        assert!(!reader.is_finished(), "reader must wait for the lock holder");
        std::fs::write(
            &auth_path,
            r#"{"opencode":{"type":"api_key","key":"under-lock"}}"#,
        )
        .unwrap();
        std::fs::remove_dir(&lock_path).unwrap();
        assert_eq!(
            reader.join().unwrap().expect("credential")["key"],
            "under-lock"
        );
        assert!(!lock_path.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn wait_for_inflight_auth_reload(path: &std::path::Path) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let in_flight = AUTH_FILE_SNAPSHOTS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(path)
                .is_some_and(|entry| entry.reload.is_some());
            if in_flight {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "expected an in-flight auth reload"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn overlapping_auth_reloads_coalesce_across_the_cross_process_lock() {
        let dir = temp_auth_dir("pi-catalog-auth-coalesce");
        let auth_path = dir.join("auth.json");
        let lock_path = pi_auth_lock_path(&auth_path);

        std::fs::write(
            &auth_path,
            r#"{"opencode":{"type":"api_key","key":"seed"}}"#,
        )
        .unwrap();
        assert_eq!(stored_auth_credential(&dir, "opencode").unwrap()["key"], "seed");

        // Another process holds the lock while this process reloads.
        std::fs::create_dir(&lock_path).unwrap();
        std::fs::write(
            &auth_path,
            r#"{"opencode":{"type":"api_key","key":"stale-one"}}"#,
        )
        .unwrap();
        let leader_dir = dir.clone();
        let leader = std::thread::spawn(move || stored_auth_credential(&leader_dir, "opencode"));
        wait_for_inflight_auth_reload(&auth_path);

        // A second in-process caller with a much shorter lock deadline joins
        // the in-flight reload instead of starting its own lock acquisition.
        let waiter_dir = dir.clone();
        let waiter = std::thread::spawn(move || {
            read_stored_auth_with_options(&waiter_dir, "opencode", auth_lock_test_options(12))
        });
        // A writer can still change the file while the reload waits; the
        // reload must snapshot the bytes read under the lock at release.
        std::fs::write(
            &auth_path,
            r#"{"opencode":{"type":"api_key","key":"under-lock"}}"#,
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(80));
        assert!(!leader.is_finished(), "leader waits for the lock holder");
        assert!(
            !waiter.is_finished(),
            "overlapping reload must coalesce instead of timing out on the lock"
        );

        std::fs::remove_dir(&lock_path).unwrap();
        let credential = leader.join().unwrap().expect("leader credential");
        assert_eq!(credential["key"], "under-lock");
        let waiter = waiter.join().unwrap();
        assert!(
            matches!(
                waiter,
                StoredAuthRead::Credential(ref value) if value["key"] == "under-lock"
            ),
            "joined reader shares the leader's under-lock snapshot"
        );
        assert!(!lock_path.exists());
        {
            let snapshots = AUTH_FILE_SNAPSHOTS.lock().unwrap();
            let entry = snapshots.get(&auth_path).expect("snapshot");
            assert!(entry.reload.is_none(), "flight must clear when it settles");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn overlapping_malformed_auth_reload_fails_closed_for_every_joiner_and_recovers() {
        let dir = temp_auth_dir("pi-catalog-auth-coalesce-malformed");
        let auth_path = dir.join("auth.json");
        let lock_path = pi_auth_lock_path(&auth_path);

        std::fs::write(
            &auth_path,
            r#"{"opencode":{"type":"api_key","key":"seed"}}"#,
        )
        .unwrap();
        assert_eq!(stored_auth_credential(&dir, "opencode").unwrap()["key"], "seed");
        let seeded_revision = auth_file_revision(&auth_path);

        std::fs::create_dir(&lock_path).unwrap();
        std::fs::write(&auth_path, r#"{"opencode":"#).unwrap();
        let leader_dir = dir.clone();
        let leader = std::thread::spawn(move || {
            read_stored_auth_with_options(&leader_dir, "opencode", auth_lock_test_options(5_000))
        });
        wait_for_inflight_auth_reload(&auth_path);

        let waiter_dir = dir.clone();
        let waiter = std::thread::spawn(move || {
            read_stored_auth_with_options(&waiter_dir, "opencode", auth_lock_test_options(12))
        });
        std::thread::sleep(Duration::from_millis(80));
        assert!(!leader.is_finished());
        assert!(
            !waiter.is_finished(),
            "malformed reload waiters share the in-flight lock wait"
        );

        std::fs::remove_dir(&lock_path).unwrap();
        assert!(matches!(leader.join().unwrap(), StoredAuthRead::Invalid));
        assert!(matches!(waiter.join().unwrap(), StoredAuthRead::Invalid));
        {
            let snapshots = AUTH_FILE_SNAPSHOTS.lock().unwrap();
            let entry = snapshots.get(&auth_path).expect("snapshot");
            assert_eq!(entry.data["opencode"]["key"], "seed");
            assert_eq!(entry.revision, seeded_revision);
            assert!(
                entry.reload.is_none(),
                "a failed reload must clear the in-flight slot"
            );
        }

        // A repaired file triggers a fresh reload after the failed one settled.
        std::fs::write(
            &auth_path,
            r#"{"opencode":{"type":"api_key","key":"recovered"}}"#,
        )
        .unwrap();
        assert_eq!(
            stored_auth_credential(&dir, "opencode").expect("recovered")["key"],
            "recovered"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_auth_reload_completion_does_not_clear_newer_flight() {
        let newer = std::sync::Arc::new(AuthReload::new());
        let stale = std::sync::Arc::new(AuthReload::new());
        let mut entry = AuthFileSnapshot {
            data: json!({}),
            revision: None,
            reload: Some(newer.clone()),
        };
        clear_auth_reload_if_current(&mut entry, &stale);
        assert!(
            entry
                .reload
                .as_ref()
                .is_some_and(|current| std::sync::Arc::ptr_eq(current, &newer)),
            "an older reload settling must not clear a newer in-flight reload"
        );
        clear_auth_reload_if_current(&mut entry, &newer);
        assert!(entry.reload.is_none());
    }

    #[test]
    fn auth_file_revision_matches_upstream_identity_fields() {
        let dir = temp_auth_dir("pi-catalog-auth-revision-fields");
        let auth_path = dir.join("auth.json");
        assert!(auth_file_revision(&auth_path).is_none());

        std::fs::write(
            &auth_path,
            r#"{"opencode":{"type":"api_key","key":"first1"}}"#,
        )
        .unwrap();
        let metadata = std::fs::metadata(&auth_path).unwrap();
        let first = auth_file_revision(&auth_path).expect("revision");
        assert_eq!(first.size, metadata.len());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(first.dev, metadata.dev());
            assert_eq!(first.ino, metadata.ino());
            assert_eq!(
                first.mtime_ns,
                metadata.mtime() as i128 * 1_000_000_000 + metadata.mtime_nsec() as i128
            );
            assert_eq!(
                first.ctime_ns,
                metadata.ctime() as i128 * 1_000_000_000 + metadata.ctime_nsec() as i128
            );
        }
        #[cfg(windows)]
        {
            let modified_ns = match metadata
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
            {
                Ok(duration) => duration.as_nanos() as i128,
                Err(error) => -(error.duration().as_nanos() as i128),
            };
            assert_eq!(first.mtime_ns, modified_ns);
            assert_ne!(first.ino, 0);
        }
        assert_eq!(first, auth_file_revision(&auth_path).unwrap());

        // NTFS can flush last-write timestamps lazily; let the clock advance so
        // the same-length rewrite still produces a distinguishable revision.
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(
            &auth_path,
            r#"{"opencode":{"type":"api_key","key":"second"}}"#,
        )
        .unwrap();
        assert_ne!(auth_file_revision(&auth_path).unwrap(), first);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn auth_snapshot_tracks_windows_file_identity_and_change_time() {
        let dir = temp_auth_dir("pi-catalog-auth-windows-revision");
        let auth_path = dir.join("auth.json");
        let replacement_path = dir.join("auth.replacement.json");
        let first_content = r#"{"opencode":{"type":"api_key","key":"first1"}}"#;
        let second_content = r#"{"opencode":{"type":"api_key","key":"second"}}"#;
        assert_eq!(first_content.len(), second_content.len());

        std::fs::write(&auth_path, first_content).unwrap();
        let first = auth_file_revision(&auth_path).expect("revision");
        let first_modified = std::fs::metadata(&auth_path).unwrap().modified().unwrap();
        assert_eq!(
            stored_auth_credential(&dir, "opencode").unwrap()["key"],
            "first1"
        );

        // A replacement with the same size and mtime must still change the
        // Windows file index, like Node's statSync dev:ino identity.
        std::fs::write(&replacement_path, second_content).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&replacement_path)
            .unwrap()
            .set_modified(first_modified)
            .unwrap();
        std::fs::rename(&replacement_path, &auth_path).unwrap();
        let replaced = auth_file_revision(&auth_path).expect("replacement revision");
        assert_eq!(replaced.size, first.size);
        assert_eq!(replaced.mtime_ns, first.mtime_ns);
        assert_eq!(replaced.dev, first.dev);
        assert_ne!(replaced.ino, first.ino);
        assert_ne!(replaced, first);
        assert_eq!(
            stored_auth_credential(&dir, "opencode").unwrap()["key"],
            "second"
        );

        // Node's ctimeNs is NTFS ChangeTime, not creation time. Changing only
        // file attributes must invalidate the cached auth revision.
        let mut permissions = std::fs::metadata(&auth_path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&auth_path, permissions).unwrap();
        let metadata_changed = auth_file_revision(&auth_path).expect("metadata revision");
        assert_eq!(metadata_changed.size, replaced.size);
        assert_eq!(metadata_changed.mtime_ns, replaced.mtime_ns);
        assert_eq!(metadata_changed.ino, replaced.ino);
        assert_ne!(metadata_changed.ctime_ns, replaced.ctime_ns);
        assert_ne!(metadata_changed, replaced);
        assert_eq!(
            stored_auth_credential(&dir, "opencode").unwrap()["key"],
            "second"
        );
        {
            let snapshots = AUTH_FILE_SNAPSHOTS.lock().unwrap();
            let snapshot = snapshots.get(&auth_path).expect("cached snapshot");
            assert_eq!(snapshot.revision, Some(metadata_changed));
        }

        let mut permissions = std::fs::metadata(&auth_path).unwrap().permissions();
        permissions.set_readonly(false);
        std::fs::set_permissions(&auth_path, permissions).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oauth_and_api_key_schema_normalization_matches_pi_1_4_0() {
        let no_env = |_: &str| -> Option<String> { None };
        let only_opencode_env = env_with(&[("OPENCODE_API_KEY", "synthetic")]);
        let dir = temp_auth_dir("pi-catalog-auth-schema");

        // Radius overlay replaces the built-in provider and has no API-key
        // handler without an explicit apiKey, so stored api_key entries and
        // unsupported schemas are not configured, while oauth is.
        std::fs::write(
            dir.join("models.json"),
            r#"{"providers":{"opencode":{"oauth":"radius","baseUrl":"https://radius.example"}}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode":{"type":"oauth","access":"a","refresh":"r","expires":4102444800000}}"#,
        )
        .unwrap();
        assert!(opencode_configured_auth_present(&dir, &no_env));
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode":{"type":"api_key","key":"synthetic"}}"#,
        )
        .unwrap();
        assert!(!opencode_configured_auth_present(&dir, &no_env));
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode":{"type":"other","key":"synthetic"}}"#,
        )
        .unwrap();
        assert!(!opencode_configured_auth_present(&dir, &only_opencode_env));

        // Adding an apiKey gives the Radius overlay an API-key handler.
        std::fs::write(
            dir.join("models.json"),
            r#"{"providers":{"opencode":{"oauth":"radius","baseUrl":"https://radius.example","apiKey":"synthetic-key"}}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode":{"type":"api_key","key":"stored-key"}}"#,
        )
        .unwrap();
        assert!(opencode_configured_auth_present(&dir, &no_env));
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode":{"type":"api_key","key":""}}"#,
        )
        .unwrap();
        assert!(!opencode_configured_auth_present(&dir, &only_opencode_env));
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode":{"type":"other","key":"stored-key"}}"#,
        )
        .unwrap();
        assert!(opencode_configured_auth_present(&dir, &no_env));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn models_json_api_key_precedence_matches_pi_1_4_0() {
        let no_env = |_: &str| -> Option<String> { None };
        let only_opencode_env = env_with(&[("OPENCODE_API_KEY", "synthetic")]);
        let dir = temp_auth_dir("pi-catalog-auth-precedence");

        // A configured models.json key is authoritative: an unresolved
        // reference does not fall back to OPENCODE_API_KEY.
        std::fs::write(
            dir.join("models.json"),
            r#"{"providers": {"opencode": {"apiKey": "${PI_CATALOG_MODELS_KEY}"}}}"#,
        )
        .unwrap();
        assert!(!opencode_configured_auth_present(&dir, &no_env));
        assert!(!opencode_configured_auth_present(&dir, &only_opencode_env));
        assert!(opencode_configured_auth_present(
            &dir,
            &env_with(&[("PI_CATALOG_MODELS_KEY", "synthetic")])
        ));
        // `ctx.env` treats a whitespace-only value as absent.
        assert!(!opencode_configured_auth_present(
            &dir,
            &env_with(&[("PI_CATALOG_MODELS_KEY", "   ")])
        ));

        // Command and literal keys count without resolution.
        for api_key in ["!opencode-config-key", "synthetic-key"] {
            let config = json!({"providers": {"opencode": {"apiKey": api_key}}});
            std::fs::write(dir.join("models.json"), config.to_string()).unwrap();
            assert!(opencode_configured_auth_present(&dir, &no_env), "{api_key}");
        }

        // An invalid models.json fails closed to an empty config, so the
        // built-in environment lookup applies again.
        std::fs::write(
            dir.join("models.json"),
            r#"{"providers": {"opencode": {"apiKey": ""}}}"#,
        )
        .unwrap();
        assert!(!opencode_configured_auth_present(&dir, &no_env));
        assert!(opencode_configured_auth_present(&dir, &only_opencode_env));

        // A stored credential owns the provider, so its key decides even when
        // models.json configures an unresolved reference or no key at all.
        std::fs::write(
            dir.join("models.json"),
            r#"{"providers": {"opencode": {"apiKey": "${PI_CATALOG_MISSING}"}}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "api_key", "key": "stored"}}"#,
        )
        .unwrap();
        assert!(opencode_configured_auth_present(&dir, &no_env));
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "api_key"}}"#,
        )
        .unwrap();
        assert!(!opencode_configured_auth_present(&dir, &no_env));

        // A composition failure discards the models.json overlay, including a
        // configured apiKey, and keeps the built-in environment lookup.
        let _ = std::fs::remove_file(dir.join("auth.json"));
        std::fs::write(
            dir.join("models.json"),
            r#"{"providers": {"opencode": {"oauth": "radius", "apiKey": "${PI_CATALOG_MISSING}"}}}"#,
        )
        .unwrap();
        assert!(!opencode_configured_auth_present(&dir, &no_env));
        assert!(opencode_configured_auth_present(&dir, &only_opencode_env));

        // With baseUrl the radius overlay composes: the configured key is
        // authoritative and the stored oauth credential counts.
        std::fs::write(
            dir.join("models.json"),
            r#"{"providers": {"opencode": {"oauth": "radius", "baseUrl": "https://radius.example", "apiKey": "${PI_CATALOG_MISSING}"}}}"#,
        )
        .unwrap();
        assert!(!opencode_configured_auth_present(&dir, &only_opencode_env));
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "oauth", "access": "a", "refresh": "r", "expires": 4102444800000}}"#,
        )
        .unwrap();
        assert!(opencode_configured_auth_present(&dir, &no_env));

        // Whitespace-only OPENCODE_API_KEY is absent for the built-in lookup.
        let _ = std::fs::remove_file(dir.join("auth.json"));
        let _ = std::fs::remove_file(dir.join("models.json"));
        assert!(!opencode_configured_auth_present(
            &dir,
            &env_with(&[("OPENCODE_API_KEY", "   ")])
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn presence_only_auth_entry_no_longer_triggers_a_catalog_merge() {
        let _catalog = lock_catalog();
        let dir = temp_auth_dir("pi-catalog-auth-gate");
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "oauth", "access": "a", "refresh": "r", "expires": 4102444800000}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("models.json"),
            r#"{"providers":{"other":{"models":[]}}}"#,
        )
        .unwrap();
        if let Ok(mut cache) = PUBLIC_CATALOG.lock() {
            *cache = Some(Cache {
                models: vec![valid_model("catalog-model")],
                fetched_at_ms: now_ms(),
            });
        }

        refresh_pi_opencode_catalog_for_environment(&dir, &[]);
        assert!(read_models_json(&dir)
            .pointer("/providers/opencode")
            .is_none());

        refresh_pi_opencode_catalog_for_environment(
            &dir,
            &[("OPENCODE_API_KEY".to_string(), "synthetic".to_string())],
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("models.json")).unwrap(),
            r#"{"providers":{"other":{"models":[]}}}"#
        );

        // Removing the oauth credential makes the environment key apply.
        std::fs::write(dir.join("auth.json"), "{}").unwrap();
        refresh_pi_opencode_catalog_for_environment(
            &dir,
            &[("OPENCODE_API_KEY".to_string(), "synthetic".to_string())],
        );
        assert!(read_models_json(&dir)
            .pointer("/providers/opencode/models")
            .is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn opencode_model_ids(value: &Value) -> Vec<&str> {
        value
            .pointer("/providers/opencode/models")
            .and_then(Value::as_array)
            .map(|models| {
                models
                    .iter()
                    .filter_map(|model| model.get("id").and_then(Value::as_str))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn store_model_ids(value: &Value) -> Vec<&str> {
        value
            .pointer("/opencode/models")
            .and_then(Value::as_array)
            .map(|models| {
                models
                    .iter()
                    .filter_map(|model| model.get("id").and_then(Value::as_str))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn read_store(dir: &std::path::Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(dir.join("models-store.json")).unwrap())
            .unwrap()
    }

    #[test]
    fn persisted_catalog_matches_pi_1_4_0_file_models_store() {
        let _catalog = lock_catalog();
        let dir = temp_auth_dir("pi-catalog-store-shape");
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "api_key", "key": "redacted"}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("models-store.json"),
            r#"{"other":{"models":[],"checkedAt":1}}"#,
        )
        .unwrap();
        if let Ok(mut cache) = PUBLIC_CATALOG.lock() {
            *cache = Some(Cache {
                models: vec![valid_model("catalog-a"), valid_model("catalog-b")],
                fetched_at_ms: now_ms(),
            });
        }

        refresh_pi_opencode_catalog(&dir);

        let store = read_store(&dir);
        let entry = store.get("opencode").expect("opencode store entry");
        assert_eq!(store_model_ids(&store), vec!["catalog-a", "catalog-b"]);
        // Upstream publishes both freshness fields as Date.now() milliseconds.
        for key in ["checkedAt", "lastModified"] {
            assert!(
                entry
                    .get(key)
                    .and_then(Value::as_f64)
                    .is_some_and(|value| value > 0.0),
                "{key}"
            );
        }
        // Another provider's persisted catalog is preserved verbatim.
        assert_eq!(store.pointer("/other/checkedAt"), Some(&json!(1)));

        // The same entries stay in models.json for CLI composition.
        let written = read_models_json(&dir);
        assert_eq!(opencode_model_ids(&written), store_model_ids(&store));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retired_catalog_models_disappear_while_user_models_stay_authoritative() {
        let _catalog = lock_catalog();
        let dir = temp_auth_dir("pi-catalog-store-retired");
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "api_key", "key": "redacted"}}"#,
        )
        .unwrap();
        let published_a = valid_model("catalog-a");
        let published_b = valid_model("catalog-b");
        std::fs::write(
            dir.join("models-store.json"),
            json!({"opencode": {"models": [published_a.clone(), published_b.clone()], "checkedAt": 1}})
                .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("models.json"),
            json!({"providers": {
                "opencode": {"models": [
                    {"id": "user-model", "api": "openai-responses", "baseUrl": "https://opencode.ai/zen/v1"},
                    published_a,
                    published_b,
                ]},
                "other": {"models": []},
            }})
            .to_string(),
        )
        .unwrap();
        if let Ok(mut cache) = PUBLIC_CATALOG.lock() {
            *cache = Some(Cache {
                models: vec![valid_model("catalog-a")],
                fetched_at_ms: now_ms(),
            });
        }

        refresh_pi_opencode_catalog(&dir);

        let written = read_models_json(&dir);
        // catalog-b is retired, user-model survives, catalog-a is not duplicated.
        assert_eq!(opencode_model_ids(&written), vec!["user-model", "catalog-a"]);
        assert!(written.pointer("/providers/other/models").is_some());
        assert_eq!(
            store_model_ids(&read_store(&dir)),
            vec!["catalog-a"],
            "store is replaced with the refreshed catalog"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edited_entry_sharing_a_catalog_id_stays_user_authored() {
        let _catalog = lock_catalog();
        let dir = temp_auth_dir("pi-catalog-store-edited");
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "api_key", "key": "redacted"}}"#,
        )
        .unwrap();
        let published = valid_model("catalog-a");
        let mut edited = published.clone();
        edited["name"] = json!("My A");
        std::fs::write(
            dir.join("models-store.json"),
            json!({"opencode": {"models": [published], "checkedAt": 1}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("models.json"),
            json!({"providers": {"opencode": {"models": [edited]}}}).to_string(),
        )
        .unwrap();
        if let Ok(mut cache) = PUBLIC_CATALOG.lock() {
            *cache = Some(Cache {
                models: vec![valid_model("catalog-b")],
                fetched_at_ms: now_ms(),
            });
        }

        refresh_pi_opencode_catalog(&dir);

        let written = read_models_json(&dir);
        let ids = opencode_model_ids(&written);
        assert_eq!(ids, vec!["catalog-a", "catalog-b"]);
        assert_eq!(
            written.pointer("/providers/opencode/models/0/name"),
            Some(&json!("My A")),
            "a user edit is not replaced by the catalog version"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn republished_catalog_entries_are_replaced_not_duplicated() {
        let _catalog = lock_catalog();
        let dir = temp_auth_dir("pi-catalog-store-idempotent");
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "api_key", "key": "redacted"}}"#,
        )
        .unwrap();
        let published_a = valid_model("catalog-a");
        let published_b = valid_model("catalog-b");
        std::fs::write(
            dir.join("models-store.json"),
            json!({"opencode": {"models": [published_a, published_b], "checkedAt": 1}})
                .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("models.json"),
            json!({"providers": {"opencode": {"models": [published_a, published_b]}}})
                .to_string(),
        )
        .unwrap();
        if let Ok(mut cache) = PUBLIC_CATALOG.lock() {
            *cache = Some(Cache {
                models: vec![valid_model("catalog-a"), valid_model("catalog-b")],
                fetched_at_ms: now_ms(),
            });
        }

        refresh_pi_opencode_catalog(&dir);

        assert_eq!(
            opencode_model_ids(&read_models_json(&dir)),
            vec!["catalog-a", "catalog-b"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn skipped_refreshes_leave_models_store_untouched() {
        let _catalog = lock_catalog();
        let offline_dir = temp_auth_dir("pi-catalog-store-offline");
        std::fs::write(
            offline_dir.join("auth.json"),
            r#"{"opencode": {"type": "api_key", "key": "redacted"}}"#,
        )
        .unwrap();
        if let Ok(mut cache) = PUBLIC_CATALOG.lock() {
            *cache = Some(Cache {
                models: vec![valid_model("catalog-model")],
                fetched_at_ms: now_ms(),
            });
        }
        refresh_pi_opencode_catalog_for_environment(
            &offline_dir,
            &[("PI_OFFLINE".to_string(), String::new())],
        );
        assert!(!offline_dir.join("models-store.json").exists());

        let foreign_dir = temp_auth_dir("pi-catalog-store-foreign");
        std::fs::write(
            foreign_dir.join("auth.json"),
            r#"{"opencode": {"type": "api_key", "key": "redacted"}}"#,
        )
        .unwrap();
        let original = r#"{"providers": {"opencode": {"models": [{"id": "custom", "api": "openai-responses", "baseUrl": "https://my-proxy.example.com/v1"}]}}}"#;
        std::fs::write(foreign_dir.join("models.json"), original).unwrap();
        refresh_pi_opencode_catalog(&foreign_dir);
        assert!(!foreign_dir.join("models-store.json").exists());
        assert_eq!(
            std::fs::read_to_string(foreign_dir.join("models.json")).unwrap(),
            original
        );
        let _ = std::fs::remove_dir_all(&offline_dir);
        let _ = std::fs::remove_dir_all(&foreign_dir);
    }

    #[test]
    fn malformed_models_store_is_not_clobbered() {
        let _catalog = lock_catalog();
        let dir = temp_auth_dir("pi-catalog-store-malformed");
        std::fs::write(
            dir.join("auth.json"),
            r#"{"opencode": {"type": "api_key", "key": "redacted"}}"#,
        )
        .unwrap();
        let malformed = r#"{"opencode": "#;
        std::fs::write(dir.join("models-store.json"), malformed).unwrap();
        if let Ok(mut cache) = PUBLIC_CATALOG.lock() {
            *cache = Some(Cache {
                models: vec![valid_model("catalog-model")],
                fetched_at_ms: now_ms(),
            });
        }

        refresh_pi_opencode_catalog(&dir);

        assert_eq!(
            std::fs::read_to_string(dir.join("models-store.json")).unwrap(),
            malformed
        );
        // The models.json composition point still carries the refreshed catalog.
        assert_eq!(
            opencode_model_ids(&read_models_json(&dir)),
            vec!["catalog-model"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn command_trimmed_success() -> &'static str {
        if cfg!(windows) {
            "!echo    synthetic-key    "
        } else {
            "!printf '  synthetic-key  \\n'"
        }
    }

    fn command_only_whitespace() -> &'static str {
        if cfg!(windows) {
            "!echo(   "
        } else {
            "!printf '     \\n'"
        }
    }

    fn command_failed() -> &'static str {
        "!exit 1"
    }

    fn command_prints_env(name: &str) -> String {
        if cfg!(windows) {
            format!("!if defined {name} echo configured")
        } else {
            format!("!test -n \"${name}\" && echo configured")
        }
    }

    fn command_appends_marker(marker: &std::path::Path) -> String {
        let marker = marker.to_string_lossy();
        if cfg!(windows) {
            format!("!echo x>>\"{marker}\" & echo configured")
        } else {
            format!("!echo x >> '{marker}' ; echo configured")
        }
    }

    fn command_prints_cwd() -> &'static str {
        if cfg!(windows) { "!cd" } else { "!pwd" }
    }

    fn command_hangs() -> &'static str {
        if cfg!(windows) {
            "!ping -n 3 127.0.0.1 >nul"
        } else {
            "!while :; do :; done"
        }
    }

    fn command_writes_marker(marker: &std::path::Path) -> String {
        let marker = marker.to_string_lossy();
        if cfg!(windows) {
            format!("!echo ran>\"{marker}\" & echo configured")
        } else {
            format!("!echo ran > '{marker}' ; echo configured")
        }
    }

    #[test]
    fn auth_json_command_keys_execute_like_pi_1_4_0() {
        let no_env = |_: &str| -> Option<String> { None };
        let empty_env: &[(String, String)] = &[];
        let started = std::time::Instant::now();
        assert_eq!(
            execute_pi_auth_command(
                command_trimmed_success(),
                &no_env,
                Some(empty_env),
                Duration::from_secs(5)
            )
            .as_deref(),
            Some("synthetic-key")
        );
        assert_eq!(
            execute_pi_auth_command(
                command_trimmed_success(),
                &no_env,
                None,
                Duration::from_secs(5)
            )
            .as_deref(),
            Some("synthetic-key")
        );
        assert_eq!(
            execute_pi_auth_command(
                command_only_whitespace(),
                &no_env,
                None,
                Duration::from_secs(5)
            ),
            None
        );
        assert_eq!(
            execute_pi_auth_command(
                command_failed(),
                &no_env,
                None,
                Duration::from_secs(5)
            ),
            None
        );
        let env_value = |_: &str| -> Option<String> { None };
        let unset_probe = command_prints_env("SYNARA_CMD_PROBE_A");
        let set_probe = command_prints_env("SYNARA_CMD_PROBE_B");
        let with_probe: Vec<(String, String)> =
            vec![("SYNARA_CMD_PROBE_B".to_string(), "1".to_string())];
        assert_eq!(
            execute_pi_auth_command(&unset_probe, &env_value, Some(empty_env), Duration::from_secs(5)),
            None
        );
        assert_eq!(
            execute_pi_auth_command(
                &set_probe,
                &env_value,
                Some(&with_probe),
                Duration::from_secs(5)
            )
            .as_deref(),
            Some("configured")
        );
        let cwd = execute_pi_auth_command(
            command_prints_cwd(),
            &env_value,
            Some(empty_env),
            Duration::from_secs(5),
        )
        .expect("cwd output");
        let current = std::env::current_dir()
            .expect("current dir")
            .to_string_lossy()
            .to_string();
        if cfg!(windows) {
            assert!(cwd.eq_ignore_ascii_case(&current), "{cwd} != {current}");
        } else {
            assert_eq!(cwd, current);
        }
        let loaded = execute_pi_auth_command(
            command_hangs(),
            &env_value,
            Some(empty_env),
            Duration::from_millis(100),
        );
        assert!(loaded.is_none());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn auth_json_command_gate_matches_pi_1_4_0() {
        let no_env = |_: &str| -> Option<String> { None };
        let only_opencode_env = env_with(&[("OPENCODE_API_KEY", "synthetic")]);
        let empty_env: &[(String, String)] = &[];
        let dir = temp_auth_dir("pi-catalog-command-gate");
        let write_auth = |value: Value| {
            std::fs::write(dir.join("auth.json"), value.to_string()).unwrap();
        };

        write_auth(json!({"opencode": {"type": "api_key", "key": command_trimmed_success()}}));
        assert!(opencode_configured_auth_present_with_environment(
            &dir,
            &no_env,
            Some(empty_env)
        ));

        for command in [command_only_whitespace(), command_failed()] {
            write_auth(json!({"opencode": {"type": "api_key", "key": command}}));
            assert!(!opencode_configured_auth_present_with_environment(
                &dir,
                &no_env,
                Some(empty_env)
            ));
            assert!(opencode_configured_auth_present_with_environment(
                &dir,
                &only_opencode_env,
                Some(empty_env)
            ));
        }

        let auth_env_probe = command_prints_env("SYNARA_CMD_GATE_PROBE");
        write_auth(json!({
            "opencode": {
                "type": "api_key",
                "key": auth_env_probe,
                "env": {"SYNARA_CMD_GATE_PROBE": "from-auth"}
            }
        }));
        assert!(!opencode_configured_auth_present_with_environment(
            &dir,
            &no_env,
            Some(empty_env)
        ));
        let gate_probe_command = command_prints_env("SYNARA_CMD_GATE_ENV");
        write_auth(json!({
            "opencode": {
                "type": "api_key",
                "key": gate_probe_command,
            }
        }));
        let probe_env = vec![("SYNARA_CMD_GATE_ENV".to_string(), "1".to_string())];
        let probe_lookup = env_with(&[("SYNARA_CMD_GATE_ENV", "1")]);
        assert!(opencode_configured_auth_present_with_environment(
            &dir,
            &probe_lookup,
            Some(&probe_env)
        ));

        let marker = dir.join("command-ran.txt");
        let command = command_writes_marker(&marker);
        write_auth(json!({"opencode": {"type": "api_key", "key": command}}));
        assert!(!marker.exists());
        assert!(opencode_configured_auth_present_with_environment(
            &dir,
            &no_env,
            Some(empty_env)
        ));
        assert!(marker.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_json_command_results_are_cached_for_process_lifetime() {
        let no_env = |_: &str| -> Option<String> { None };
        let empty_env: &[(String, String)] = &[];
        let dir = temp_auth_dir("pi-catalog-command-cache");
        let marker = dir.join("cached-command-ran.txt");
        let command = command_appends_marker(&marker);
        std::fs::write(
            dir.join("auth.json"),
            json!({"opencode":{"type":"api_key","key":command}}).to_string(),
        )
        .unwrap();
        assert!(opencode_configured_auth_present_with_environment(
            &dir,
            &no_env,
            Some(empty_env)
        ));
        assert!(opencode_configured_auth_present_with_environment(
            &dir,
            &no_env,
            Some(empty_env)
        ));
        let marker_text = std::fs::read_to_string(&marker).unwrap();
        assert_eq!(
            marker_text.lines().filter(|line| !line.trim().is_empty()).count(),
            1,
            "Pi caches a resolved command key by its full config string"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_json_object_api_keys_fail_closed_without_env_fallback() {
        let no_env = |_: &str| -> Option<String> { None };
        let only_opencode_env = env_with(&[("OPENCODE_API_KEY", "synthetic")]);
        let empty_env: &[(String, String)] = &[];
        let dir = temp_auth_dir("pi-catalog-object-key");
        let configs = [
            r#"{"opencode":{"type":"api_key","key":{"command":"echo hi"}}}"#,
            r#"{"opencode":{"type":"api_key","key":null}}"#,
            r#"{"opencode":{"type":"api_key","key":false}}"#,
            r#"{"opencode":{"type":"api_key","key":0}}"#,
            r#"{"opencode":{"type":"api_key","key":["echo"]}}"#,
        ];
        for content in configs {
            std::fs::write(dir.join("auth.json"), content).unwrap();
            assert!(!opencode_configured_auth_present_with_environment(&dir, &only_opencode_env, Some(empty_env)), "{content}");
            assert!(!opencode_configured_auth_present_with_environment(&dir, &no_env, Some(empty_env)), "{content}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn models_json_command_is_counted_without_execution() {
        let no_env = |_: &str| -> Option<String> { None };
        let empty_env: &[(String, String)] = &[];
        let dir = temp_auth_dir("pi-catalog-models-command");
        let marker = dir.join("models-command-ran.txt");
        let command = command_writes_marker(&marker);
        std::fs::write(
            dir.join("models.json"),
            json!({"providers":{"opencode":{"apiKey": command}}}).to_string(),
        )
        .unwrap();
        assert!(opencode_configured_auth_present_with_environment(&dir, &no_env, Some(empty_env)));
        assert!(!marker.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_json_command_gate_refreshes_and_persists_catalog() {
        let _catalog = lock_catalog();
        let dir = temp_auth_dir("pi-catalog-command-refresh");
        let marker = dir.join("refresh-marker.txt");
        let command = command_writes_marker(&marker);
        std::fs::write(
            dir.join("auth.json"),
            json!({"opencode":{"type":"api_key","key":command}}).to_string(),
        )
        .unwrap();
        let sentinel = r#"{"providers":{"other":{"models":[]}}}"#;
        std::fs::write(dir.join("models.json"), sentinel).unwrap();
        if let Ok(mut c) = PUBLIC_CATALOG.lock() {
            *c = Some(Cache {
                models: vec![valid_model("catalog-model")],
                fetched_at_ms: now_ms(),
            });
        }
        refresh_pi_opencode_catalog_for_environment(
            &dir,
            &[("PI_OFFLINE".to_string(), String::new())],
        );
        assert!(!marker.exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("models.json")).unwrap(),
            sentinel
        );
        refresh_pi_opencode_catalog_for_environment(&dir, &[]);
        assert!(marker.exists());
        let written = read_models_json(&dir);
        assert_eq!(opencode_model_ids(&written), vec!["catalog-model"]);
        assert_eq!(store_model_ids(&read_store(&dir)), vec!["catalog-model"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn oauth_time_ms() -> i64 {
        1_700_000_000_000
    }

    fn serve_one_http(
        status: &str,
        body: &str,
    ) -> (String, std::thread::JoinHandle<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let status = status.to_string();
        let body = body.to_string();
        let handle = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() >= deadline {
                            return String::new();
                        }
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => return String::new(),
                }
            };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        request.extend_from_slice(&buffer[..read]);
                        if let Some(header_end) =
                            request.windows(4).position(|bytes| bytes == b"\r\n\r\n")
                        {
                            let head = String::from_utf8_lossy(&request[..header_end]);
                            let content_length = head
                                .lines()
                                .find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    if name.eq_ignore_ascii_case("content-length") {
                                        value.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            if request.len() >= header_end + 4 + content_length {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let body_bytes = body.as_bytes();
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body_bytes.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(body_bytes);
            let _ = stream.flush();
            String::from_utf8_lossy(&request).to_string()
        });
        (format!("http://127.0.0.1:{port}"), handle)
    }

    #[test]
    fn oauth_credential_shape_and_expiry_detection_match_pi_1_4_0() {
        let now = oauth_time_ms();
        let valid = |expires: Value| {
            json!({"type": "oauth", "access": "access", "refresh": "refresh", "expires": expires})
        };
        for malformed in [
            json!({"type": "oauth"}),
            json!({"type": "oauth", "access": "a", "refresh": "r"}),
            json!({"type": "oauth", "access": "a", "refresh": "r", "expires": "soon"}),
            json!({"type": "oauth", "access": "a", "refresh": "r", "expires": null}),
            json!({"type": "oauth", "access": "a", "refresh": "r", "expires": true}),
            json!({"type": "oauth", "access": "", "refresh": "r", "expires": now + 3600_000}),
            json!({"type": "oauth", "access": "a", "refresh": "", "expires": now + 3600_000}),
            json!({"type": "api_key", "access": "a", "refresh": "r", "expires": now + 3600_000}),
        ] {
            assert!(OAuthCredential::parse(&malformed).is_none(), "{malformed}");
            assert!(!oauth_credential_shape_valid(&malformed), "{malformed}");
        }
        let within = OAuthCredential::parse(&valid(json!(now + 4 * 60 * 1000))).unwrap();
        assert!(within.expires_within(now, PI_OAUTH_MINIMUM_VALIDITY_MS));
        assert!(!within.expired_at(now));
        let outside = OAuthCredential::parse(&valid(json!(now + 6 * 60 * 1000))).unwrap();
        assert!(!outside.expires_within(now, PI_OAUTH_MINIMUM_VALIDITY_MS));
        let expired = OAuthCredential::parse(&valid(json!(now))).unwrap();
        assert!(expired.expired_at(now));
        assert!(OAuthCredential::parse(&valid(json!(now as f64 + 0.5))).is_some());
    }

    #[test]
    fn malformed_and_unsupported_oauth_credentials_fail_closed() {
        let now = oauth_time_ms();
        let only_opencode_env = env_with(&[("OPENCODE_API_KEY", "synthetic")]);
        let dir = temp_auth_dir("pi-catalog-oauth-malformed");
        std::fs::write(
            dir.join("models.json"),
            r#"{"providers":{"opencode":{"oauth":"radius","baseUrl":"http://127.0.0.1:1","apiKey":"synthetic-key"}}}"#,
        )
        .unwrap();
        for content in [
            json!({"opencode": {"type": "oauth"}}),
            json!({"opencode": {"type": "oauth", "access": "a", "refresh": "", "expires": now + 3600_000}}),
            json!({"opencode": {"type": "oauth", "access": "a", "refresh": "r", "expires": "never"}}),
        ] {
            std::fs::write(dir.join("auth.json"), content.to_string()).unwrap();
            assert!(!opencode_configured_auth_present(&dir, &only_opencode_env));
        }
        let _ = std::fs::remove_dir_all(&dir);

        let dir = temp_auth_dir("pi-catalog-oauth-unsupported");
        std::fs::write(
            dir.join("auth.json"),
            json!({
                "opencode": {
                    "type": "oauth",
                    "access": "a",
                    "refresh": "r",
                    "expires": now + 3600_000
                }
            })
            .to_string(),
        )
        .unwrap();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        assert!(resolve_stored_oauth_credential_with_transport(
            &dir,
            "opencode",
            None,
            now,
            None,
            |_, _, _| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                None
            },
        )
        .is_none());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oauth_refresh_persists_credential_and_invalidates_snapshot() {
        let now = oauth_time_ms();
        let dir = temp_auth_dir("pi-catalog-oauth-persist");
        let auth_path = dir.join("auth.json");
        std::fs::write(
            &auth_path,
            json!({
                "unrelated": {"type": "api_key", "key": "keep"},
                "opencode": {
                    "type": "oauth",
                    "access": "old-access",
                    "refresh": "old-refresh",
                    "expires": now - 1
                }
            })
            .to_string(),
        )
        .unwrap();
        let cached = stored_auth_credential(&dir, "opencode").unwrap();
        assert_eq!(cached["access"], "old-access");
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let token_url = "https://radius.example/v1/oauth/token";
        let resolved = resolve_stored_oauth_credential_with_transport(
            &dir,
            "opencode",
            Some(token_url),
            now,
            None,
            |url, refresh, at| {
                assert_eq!(url, token_url);
                assert_eq!(refresh, "old-refresh");
                assert_eq!(at, now);
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Some(json!({
                    "type": "oauth",
                    "access": "new-access",
                    "refresh": "new-refresh",
                    "expires": at + 3600_000,
                    "scope": "gateway offline_access"
                }))
            },
        )
        .expect("refreshed credential");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(!dir.join("auth.json.lock").exists());
        assert_eq!(resolved.access, "new-access");
        let updated: Value =
            serde_json::from_str(&std::fs::read_to_string(&auth_path).unwrap()).unwrap();
        assert_eq!(updated["opencode"]["access"], "new-access");
        assert_eq!(updated["opencode"]["refresh"], "new-refresh");
        assert_eq!(updated["opencode"]["expires"], json!(now + 3600_000));
        assert_eq!(updated["opencode"]["scope"], "gateway offline_access");
        assert_eq!(updated["unrelated"]["key"], "keep");
        {
            let snapshots = AUTH_FILE_SNAPSHOTS.lock().unwrap();
            let snapshot = snapshots.get(&auth_path).expect("cached snapshot");
            assert!(
                snapshot.revision.is_none(),
                "a persisted update must invalidate the cached revision"
            );
            assert_eq!(snapshot.data["opencode"]["access"], "new-access");
        }
        assert_eq!(
            stored_auth_credential(&dir, "opencode").unwrap()["access"],
            "new-access"
        );
        let resolved_again = resolve_stored_oauth_credential_with_transport(
            &dir,
            "opencode",
            Some(token_url),
            now,
            None,
            |_, _, _| {
                calls.fetch_add(100, std::sync::atomic::Ordering::SeqCst);
                None
            },
        )
        .expect("fresh persisted credential");
        assert_eq!(resolved_again.access, "new-access");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oauth_refresh_failures_and_expired_results_fail_closed() {
        let now = oauth_time_ms();
        let dir = temp_auth_dir("pi-catalog-oauth-fail");
        let auth_path = dir.join("auth.json");
        let original = json!({
            "opencode": {
                "type": "oauth",
                "access": "old-access",
                "refresh": "old-refresh",
                "expires": now - 1
            }
        });
        std::fs::write(&auth_path, original.to_string()).unwrap();
        let token_url = "https://radius.example/v1/oauth/token";
        let before = std::fs::read_to_string(&auth_path).unwrap();
        for outcome in [
            None,
            Some(json!({"type": "oauth", "access": "new-access", "refresh": "new-refresh"})),
            Some(json!({"type": "oauth", "access": "new-access", "refresh": "new-refresh", "expires": "later"})),
            Some(json!({"type": "oauth", "access": "new-access", "refresh": "new-refresh", "expires": now - 1})),
        ] {
            assert!(resolve_stored_oauth_credential_with_transport(
                &dir,
                "opencode",
                Some(token_url),
                now,
                None,
                |_, _, _| outcome.clone(),
            )
            .is_none());
            assert_eq!(std::fs::read_to_string(&auth_path).unwrap(), before);
        }
        assert!(!dir.join("auth.json.lock").exists());
        let resolved = resolve_stored_oauth_credential_with_transport(
            &dir,
            "opencode",
            Some(token_url),
            now,
            Some(10 * 60 * 1000),
            |_, _, at| {
                Some(json!({
                    "type": "oauth",
                    "access": "short",
                    "refresh": "new-refresh",
                    "expires": at + 60_000
                }))
            },
        );
        assert!(resolved.is_none());
        let updated: Value =
            serde_json::from_str(&std::fs::read_to_string(&auth_path).unwrap()).unwrap();
        assert_eq!(updated["opencode"]["access"], "short");
        std::fs::write(&auth_path, r#"{"opencode":{"type":"oauth","access":"a"}}"#).unwrap();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        assert!(resolve_stored_oauth_credential_with_transport(
            &dir,
            "opencode",
            Some(token_url),
            now,
            None,
            |_, _, _| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                None
            },
        )
        .is_none());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn radius_oauth_gate_refreshes_token_persists_and_reuses_it() {
        let (base_url, server) = serve_one_http(
            "200 OK",
            r#"{"access_token":"new-access","refresh_token":"new-refresh","expires_in":3600,"scope":"gateway offline_access"}"#,
        );
        let dir = temp_auth_dir("pi-catalog-oauth-http");
        let auth_path = dir.join("auth.json");
        std::fs::write(
            &auth_path,
            json!({
                "other": {"type": "api_key", "key": "keep"},
                "opencode": {
                    "type": "oauth",
                    "access": "old-access",
                    "refresh": "old-refresh",
                    "expires": 1
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("models.json"),
            json!({"providers": {"opencode": {"oauth": "radius", "baseUrl": base_url}}})
                .to_string(),
        )
        .unwrap();
        assert!(opencode_configured_auth_present(&dir, &|_| None));
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /v1/oauth/token "), "{request}");
        let lower = request.to_ascii_lowercase();
        assert!(lower.contains("content-type: application/x-www-form-urlencoded"));
        let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
        assert!(body.contains("grant_type=refresh_token"), "{body}");
        assert!(body.contains("client_id=pi-gateway"), "{body}");
        assert!(body.contains("refresh_token=old-refresh"), "{body}");
        let updated: Value =
            serde_json::from_str(&std::fs::read_to_string(&auth_path).unwrap()).unwrap();
        assert_eq!(updated["opencode"]["access"], "new-access");
        assert_eq!(updated["opencode"]["refresh"], "new-refresh");
        assert_eq!(updated["opencode"]["scope"], "gateway offline_access");
        assert_eq!(updated["other"]["key"], "keep");
        assert!(updated["opencode"]["expires"].as_i64().unwrap() > now_ms());
        std::fs::write(
            dir.join("models.json"),
            r#"{"providers":{"opencode":{"oauth":"radius","baseUrl":"http://127.0.0.1:1"}}}"#,
        )
        .unwrap();
        let started = std::time::Instant::now();
        assert!(opencode_configured_auth_present(&dir, &|_| None));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn radius_oauth_refresh_failure_fails_closed_without_fallback() {
        let (base_url, server) = serve_one_http(
            "400 Bad Request",
            r#"{"error":"invalid_grant","error_description":"refresh token secret"}"#,
        );
        let dir = temp_auth_dir("pi-catalog-oauth-refresh-fail");
        let auth_path = dir.join("auth.json");
        let original = json!({
            "opencode": {
                "type": "oauth",
                "access": "old-access",
                "refresh": "old-refresh",
                "expires": 1
            }
        });
        std::fs::write(&auth_path, original.to_string()).unwrap();
        std::fs::write(
            dir.join("models.json"),
            json!({"providers":{"opencode":{"oauth":"radius","baseUrl":base_url,"apiKey":"configured-key"}}})
                .to_string(),
        )
        .unwrap();
        let env = env_with(&[("OPENCODE_API_KEY", "synthetic")]);
        assert!(!opencode_configured_auth_present_with_environment(
            &dir,
            &env,
            Some(&[])
        ));
        let request = server.join().unwrap();
        assert!(request.contains("refresh_token=old-refresh"));
        assert_eq!(std::fs::read_to_string(&auth_path).unwrap(), original.to_string());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_oauth_resolution_refreshes_the_rotation_once() {
        let now = oauth_time_ms();
        let dir = temp_auth_dir("pi-catalog-oauth-concurrent");
        let auth_path = dir.join("auth.json");
        std::fs::write(
            &auth_path,
            json!({
                "opencode": {
                    "type": "oauth",
                    "access": "old-access",
                    "refresh": "old-refresh",
                    "expires": now - 1
                }
            })
            .to_string(),
        )
        .unwrap();
        let token_url = "https://radius.example/v1/oauth/token";
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let results = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        resolve_stored_oauth_credential_with_transport(
                            &dir,
                            "opencode",
                            Some(token_url),
                            now,
                            None,
                            |_, _, at| {
                                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                Some(json!({
                                    "type": "oauth",
                                    "access": "new-access",
                                    "refresh": "new-refresh",
                                    "expires": at + 3600_000
                                }))
                            },
                        )
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(
            results
                .iter()
                .all(|result| result
                    .as_ref()
                    .is_some_and(|credential| credential.access == "new-access"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn radius_oauth_token_url_strips_v1_and_uses_gateway_origin() {
        assert_eq!(
            radius_oauth_token_url("https://radius.example").as_deref(),
            Some("https://radius.example/v1/oauth/token")
        );
        assert_eq!(
            radius_oauth_token_url("https://radius.example/v1/").as_deref(),
            Some("https://radius.example/v1/oauth/token")
        );
        assert_eq!(
            radius_oauth_token_url("radius.example:8443").as_deref(),
            Some("https://radius.example:8443/v1/oauth/token")
        );
        assert_eq!(
            radius_oauth_token_url("https://radius.example/prefix/v1").as_deref(),
            Some("https://radius.example/v1/oauth/token")
        );
        assert!(radius_oauth_token_url("https://").is_none());
        assert!(radius_oauth_token_url("   ").is_none());
    }

    fn auth_lock_test_options(wait_ms: u64) -> PiAuthLockOptions {
        PiAuthLockOptions {
            stale: PI_AUTH_LOCK_STALE,
            wait: Duration::from_millis(wait_ms),
            max_delay: Duration::from_millis(2),
            max_windows_permission_retries: 2,
            update: PI_AUTH_LOCK_UPDATE,
        }
    }

    fn auth_lock_heartbeat_options(wait_ms: u64, update_ms: u64) -> PiAuthLockOptions {
        PiAuthLockOptions {
            update: Duration::from_millis(update_ms),
            ..auth_lock_test_options(wait_ms)
        }
    }

    fn wait_for_lock_compromised(guard: &PiAuthLockGuard) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !guard.is_compromised() {
            assert!(
                std::time::Instant::now() < deadline,
                "heartbeat must mark the compromised lock"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn auth_lock_matches_pi_lockfile_path_and_lifetime() {
        let dir = temp_auth_dir("pi-auth-lock-path");
        let auth_path = dir.join("auth.json");
        assert_eq!(pi_auth_lock_path(&auth_path), dir.join("auth.json.lock"));
        let defaults = PiAuthLockOptions::default();
        assert_eq!(defaults.stale, Duration::from_millis(30_000));
        assert_eq!(defaults.wait, Duration::from_millis(30_000));
        assert_eq!(defaults.max_delay, Duration::from_millis(2_000));
        assert_eq!(defaults.max_windows_permission_retries, 5);
        assert_eq!(defaults.update, Duration::from_millis(15_000));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_lock_reclaims_only_stale_directory_and_releases_cleanup() {
        let dir = temp_auth_dir("pi-auth-lock-stale");
        let auth_path = dir.join("auth.json");
        let lock_path = pi_auth_lock_path(&auth_path);
        std::fs::create_dir(&lock_path).unwrap();
        let modified = std::fs::metadata(&lock_path).unwrap().modified().unwrap();
        let stale = PI_AUTH_LOCK_STALE;

        let at_threshold = modified + stale;
        assert!(
            acquire_pi_auth_lock_with(
                &lock_path,
                auth_lock_test_options(12),
                || at_threshold,
            )
            .is_err()
        );
        assert!(lock_path.is_dir());

        let past_stale = modified + stale + Duration::from_millis(1);
        let guard = acquire_pi_auth_lock_with(&lock_path, auth_lock_test_options(12), || {
            past_stale
        })
        .expect("stale lock directory should be reclaimed");
        assert!(lock_path.is_dir());
        guard.release().unwrap();
        assert!(!lock_path.exists());

        std::fs::create_dir(&lock_path).unwrap();
        let modified = std::fs::metadata(&lock_path).unwrap().modified().unwrap();
        let past_stale = modified + stale + Duration::from_millis(1);
        let guard =
            acquire_pi_auth_lock_with(&lock_path, auth_lock_test_options(12), || past_stale)
                .unwrap();
        std::fs::remove_dir(&lock_path).unwrap();
        assert!(guard.release().is_ok(), "ENOENT on release is ignored");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_lock_conflict_fails_closed_without_write_or_refresh() {
        let now = oauth_time_ms();
        let dir = temp_auth_dir("pi-auth-lock-conflict");
        let auth_path = dir.join("auth.json");
        let lock_path = pi_auth_lock_path(&auth_path);
        let original = json!({
            "opencode": {
                "type": "oauth",
                "access": "old-access",
                "refresh": "old-refresh",
                "expires": now - 1
            }
        });
        std::fs::write(&auth_path, original.to_string()).unwrap();
        std::fs::create_dir(&lock_path).unwrap();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let resolved = resolve_stored_oauth_credential_with_transport_and_lock_options(
            &dir,
            "opencode",
            Some("https://radius.example/v1/oauth/token"),
            now,
            None,
            |_, _, at| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Some(json!({
                    "type": "oauth",
                    "access": "new-access",
                    "refresh": "new-refresh",
                    "expires": at + 3600_000
                }))
            },
            auth_lock_test_options(12),
        );
        assert!(resolved.is_none());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            std::fs::read_to_string(&auth_path).unwrap(),
            original.to_string()
        );
        assert!(lock_path.is_dir(), "a live holder's lock must not be removed");
        std::fs::remove_dir(&lock_path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_lock_serializes_concurrent_mutations_from_disk() {
        let dir = temp_auth_dir("pi-auth-lock-concurrent");
        let auth_path = dir.join("auth.json");
        let lock_path = pi_auth_lock_path(&auth_path);
        std::fs::write(
            &auth_path,
            json!({
                "unrelated": {"type": "api_key", "key": "keep"},
                "opencode": {
                    "type": "oauth",
                    "access": "old-access",
                    "refresh": "old-refresh",
                    "expires": 1
                }
            })
            .to_string(),
        )
        .unwrap();
        let mutations = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let results = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let mutations = mutations.clone();
                    let auth_path = &auth_path;
                    scope.spawn(move || {
                        modify_auth_credential_with_lock_options(
                            auth_path,
                            "opencode",
                            |current| {
                                let Some(current) = current else {
                                    return Ok(None);
                                };
                                if current["access"] == "new-access" {
                                    return Ok(None);
                                }
                                std::thread::sleep(Duration::from_millis(60));
                                mutations.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                Ok(Some(json!({
                                    "type": "oauth",
                                    "access": "new-access",
                                    "refresh": "new-refresh",
                                    "expires": 2
                                })))
                            },
                            auth_lock_test_options(30_000),
                        )
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(
            mutations.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the disk lock must serialize the read-modify-write"
        );
        for result in results {
            let credential = result.expect("serialized mutation").expect("updated credential");
            assert_eq!(credential["access"], "new-access");
        }
        assert!(!lock_path.exists());
        let updated: Value =
            serde_json::from_str(&std::fs::read_to_string(&auth_path).unwrap()).unwrap();
        assert_eq!(updated["opencode"]["access"], "new-access");
        assert_eq!(updated["unrelated"]["key"], "keep");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_lock_releases_on_mutation_failure_and_preserves_file() {
        let dir = temp_auth_dir("pi-auth-lock-failure");
        let auth_path = dir.join("auth.json");
        let lock_path = pi_auth_lock_path(&auth_path);
        let original = json!({"opencode": {"type": "api_key", "key": "keep"}});
        std::fs::write(&auth_path, original.to_string()).unwrap();
        let result = modify_auth_credential_with_lock_options(
            &auth_path,
            "opencode",
            |_| Err(()),
            auth_lock_test_options(100),
        );
        assert!(result.is_err());
        assert!(!lock_path.exists());
        assert_eq!(
            std::fs::read_to_string(&auth_path).unwrap(),
            original.to_string()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn remove_lock_dir_with_retry(lock_path: &std::path::Path) {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            match std::fs::remove_dir(lock_path) {
                Ok(()) => return,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("remove lock directory: {error:?}"),
            }
        }
    }

    #[test]
    fn auth_lock_heartbeat_refreshes_mtime_while_held_and_releases_cleanup() {
        let dir = temp_auth_dir("pi-auth-lock-heartbeat");
        let auth_path = dir.join("auth.json");
        let lock_path = pi_auth_lock_path(&auth_path);
        let guard = acquire_pi_auth_lock_with(
            &lock_path,
            auth_lock_heartbeat_options(100, 5),
            std::time::SystemTime::now,
        )
        .expect("acquire lock");
        let before = std::fs::metadata(&lock_path).unwrap().modified().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let current = std::fs::metadata(&lock_path).unwrap().modified().unwrap();
            if current != before {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "heartbeat must refresh the held lock directory mtime"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!guard.is_compromised());
        guard.release().unwrap();
        assert!(!lock_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_lock_heartbeat_compromises_replaced_lock_and_preserves_new_holder() {
        let dir = temp_auth_dir("pi-auth-lock-replaced");
        let auth_path = dir.join("auth.json");
        let lock_path = pi_auth_lock_path(&auth_path);
        let guard = acquire_pi_auth_lock_with(
            &lock_path,
            auth_lock_heartbeat_options(100, 5),
            std::time::SystemTime::now,
        )
        .expect("acquire lock");
        remove_lock_dir_with_retry(&lock_path);
        std::fs::create_dir(&lock_path).unwrap();
        set_pi_auth_lock_mtime(
            &lock_path,
            std::time::SystemTime::now() + Duration::from_secs(1),
        )
        .unwrap();
        wait_for_lock_compromised(&guard);
        assert!(guard.release().is_err());
        assert!(
            lock_path.is_dir(),
            "compromised release must not remove a newer holder's lock"
        );
        remove_lock_dir_with_retry(&lock_path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_lock_heartbeat_compromises_missing_lock() {
        let dir = temp_auth_dir("pi-auth-lock-missing");
        let auth_path = dir.join("auth.json");
        let lock_path = pi_auth_lock_path(&auth_path);
        let guard = acquire_pi_auth_lock_with(
            &lock_path,
            auth_lock_heartbeat_options(100, 5),
            std::time::SystemTime::now,
        )
        .expect("acquire lock");
        remove_lock_dir_with_retry(&lock_path);
        wait_for_lock_compromised(&guard);
        assert!(guard.release().is_err());
        assert!(!lock_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_lock_heartbeat_tick_refreshes_owner_mtime_and_enforces_stale_threshold() {
        let dir = temp_auth_dir("pi-auth-lock-heartbeat-tick");
        let auth_path = dir.join("auth.json");
        let lock_path = pi_auth_lock_path(&auth_path);
        let options = PiAuthLockOptions {
            update: Duration::from_secs(3600),
            ..auth_lock_test_options(100)
        };
        let guard =
            acquire_pi_auth_lock_with(&lock_path, options, std::time::SystemTime::now).unwrap();
        let before = std::fs::metadata(&lock_path).unwrap().modified().unwrap();
        let tick_now = before + Duration::from_secs(10);
        let next = guard
            .tick_heartbeat_for_test(PI_AUTH_LOCK_STALE, PI_AUTH_LOCK_UPDATE, tick_now)
            .expect("owned fresh lock keeps heartbeating");
        assert_eq!(next, PI_AUTH_LOCK_UPDATE);
        assert!(
            std::fs::metadata(&lock_path).unwrap().modified().unwrap() > before,
            "heartbeat tick must update the lock directory mtime"
        );
        assert!(!guard.is_compromised());

        let t = std::time::UNIX_EPOCH + Duration::from_secs(100);
        assert!(!pi_auth_lock_is_over_threshold(
            t,
            PI_AUTH_LOCK_STALE,
            t + PI_AUTH_LOCK_STALE
        ));
        assert!(pi_auth_lock_is_over_threshold(
            t,
            PI_AUTH_LOCK_STALE,
            t + PI_AUTH_LOCK_STALE + Duration::from_millis(1)
        ));

        remove_lock_dir_with_retry(&lock_path);
        assert!(
            guard
                .tick_heartbeat_for_test(PI_AUTH_LOCK_STALE, PI_AUTH_LOCK_UPDATE, tick_now)
                .is_none()
        );
        assert!(guard.is_compromised());
        assert!(guard.release().is_err());
        assert!(!lock_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_lock_compromised_during_mutation_fails_closed_without_write() {
        let dir = temp_auth_dir("pi-auth-lock-compromised-mutation");
        let auth_path = dir.join("auth.json");
        let lock_path = pi_auth_lock_path(&auth_path);
        let original = json!({"opencode": {"type": "api_key", "key": "keep"}});
        std::fs::write(&auth_path, original.to_string()).unwrap();
        let result = modify_auth_credential_with_lock_options(
            &auth_path,
            "opencode",
            |_| {
                remove_lock_dir_with_retry(&lock_path);
                std::fs::create_dir(&lock_path).unwrap();
                set_pi_auth_lock_mtime(
                    &lock_path,
                    std::time::SystemTime::now() + Duration::from_secs(1),
                )
                .unwrap();
                std::thread::sleep(Duration::from_millis(50));
                Ok(Some(json!({"type": "api_key", "key": "changed"})))
            },
            auth_lock_heartbeat_options(1_000, 2),
        );
        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(&auth_path).unwrap(),
            original.to_string(),
            "a compromised lock must not persist the mutation"
        );
        assert!(
            lock_path.is_dir(),
            "compromised release must leave the newer holder's lock in place"
        );
        remove_lock_dir_with_retry(&lock_path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn modify_noop_refreshes_read_state_and_write_invalidates_revision() {
        let dir = temp_auth_dir("pi-auth-modify-cache");
        let auth_path = dir.join("auth.json");
        std::fs::write(
            &auth_path,
            json!({
                "opencode": {"type": "api_key", "key": "seed"},
                "other": {"type": "api_key", "key": "keep"}
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            stored_auth_credential(&dir, "opencode").unwrap()["key"],
            "seed"
        );

        // Another writer replaces the file. A no-op modify reads disk under
        // the lock and refreshes cached data and revision without writing.
        let disk_before = json!({
            "opencode": {"type": "api_key", "key": "disk-fresh"},
            "other": {"type": "api_key", "key": "keep"}
        });
        std::fs::write(&auth_path, disk_before.to_string()).unwrap();
        let disk_revision = auth_file_revision(&auth_path);
        let result = modify_auth_credential_with_lock_options(
            &auth_path,
            "opencode",
            |current| {
                assert_eq!(current.unwrap()["key"], "disk-fresh");
                Ok(None)
            },
            auth_lock_test_options(100),
        )
        .expect("no-op modify")
        .expect("current credential");
        assert_eq!(result["key"], "disk-fresh");
        assert_eq!(
            std::fs::read_to_string(&auth_path).unwrap(),
            disk_before.to_string()
        );
        {
            let snapshots = AUTH_FILE_SNAPSHOTS.lock().unwrap();
            let entry = snapshots.get(&auth_path).expect("snapshot");
            assert_eq!(entry.data["opencode"]["key"], "disk-fresh");
            assert_eq!(entry.data["other"]["key"], "keep");
            assert_eq!(entry.revision, disk_revision);
        }

        // A write invalidates the cached revision and persists other providers.
        let written = modify_auth_credential_with_lock_options(
            &auth_path,
            "opencode",
            |current| {
                assert_eq!(current.unwrap()["key"], "disk-fresh");
                Ok(Some(json!({"type": "api_key", "key": "written"})))
            },
            auth_lock_test_options(100),
        )
        .expect("write modify")
        .expect("new credential");
        assert_eq!(written["key"], "written");
        assert!(!pi_auth_lock_path(&auth_path).exists());
        {
            let snapshots = AUTH_FILE_SNAPSHOTS.lock().unwrap();
            let entry = snapshots.get(&auth_path).expect("snapshot");
            assert_eq!(entry.data["opencode"]["key"], "written");
            assert_eq!(entry.data["other"]["key"], "keep");
            assert!(
                entry.revision.is_none(),
                "write must invalidate the cached revision"
            );
        }
        assert_eq!(
            stored_auth_credential(&dir, "opencode").unwrap()["key"],
            "written"
        );
        {
            let snapshots = AUTH_FILE_SNAPSHOTS.lock().unwrap();
            let entry = snapshots.get(&auth_path).expect("snapshot");
            assert_eq!(entry.revision, auth_file_revision(&auth_path));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn overlapping_reload_waits_for_modify_lock_and_shares_written_snapshot() {
        let dir = temp_auth_dir("pi-auth-modify-overlap");
        let auth_path = dir.join("auth.json");
        let lock_path = pi_auth_lock_path(&auth_path);
        std::fs::write(
            &auth_path,
            json!({
                "opencode": {"type": "api_key", "key": "seed"},
                "other": {"type": "api_key", "key": "keep"}
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            stored_auth_credential(&dir, "opencode").unwrap()["key"],
            "seed"
        );

        // A file revision change is pending while the modifier acquires the
        // cross-process lock.
        std::fs::write(
            &auth_path,
            json!({
                "opencode": {"type": "api_key", "key": "pending"},
                "other": {"type": "api_key", "key": "keep"}
            })
            .to_string(),
        )
        .unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let modify_dir = dir.clone();
        let modifier = std::thread::spawn(move || {
            modify_auth_credential_with_lock_options(
                &modify_dir.join("auth.json"),
                "opencode",
                |current| {
                    assert_eq!(current.unwrap()["key"], "pending");
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(Some(json!({"type": "api_key", "key": "written"})))
                },
                auth_lock_test_options(5_000),
            )
        });
        entered_rx.recv().unwrap();

        // A reader sees the pending revision, starts the single-flight reload,
        // and waits for the modifier's cross-process lock.
        let reader_dir = dir.clone();
        let reader = std::thread::spawn(move || stored_auth_credential(&reader_dir, "opencode"));
        wait_for_inflight_auth_reload(&auth_path);

        // A second reader joins the in-flight reload with a tight lock budget.
        let waiter_dir = dir.clone();
        let waiter = std::thread::spawn(move || {
            read_stored_auth_with_options(&waiter_dir, "opencode", auth_lock_test_options(12))
        });
        std::thread::sleep(Duration::from_millis(80));
        assert!(!modifier.is_finished(), "modifier still holds the lock");
        assert!(!reader.is_finished(), "reload waits for the lock holder");
        assert!(
            !waiter.is_finished(),
            "joined reload waits without acquiring the lock itself"
        );
        release_tx.send(()).unwrap();

        let modifier_result = modifier.join().unwrap().expect("modifier result");
        assert_eq!(modifier_result.unwrap()["key"], "written");
        assert_eq!(reader.join().unwrap().expect("reader")["key"], "written");
        let waiter_result = waiter.join().unwrap();
        assert!(
            matches!(
                waiter_result,
                StoredAuthRead::Credential(ref value) if value["key"] == "written"
            ),
            "joined reader shares the post-modify under-lock snapshot"
        );
        assert!(!lock_path.exists());

        let persisted: Value =
            serde_json::from_str(&std::fs::read_to_string(&auth_path).unwrap()).unwrap();
        assert_eq!(persisted["opencode"]["key"], "written");
        assert_eq!(persisted["other"]["key"], "keep");
        {
            let snapshots = AUTH_FILE_SNAPSHOTS.lock().unwrap();
            let entry = snapshots.get(&auth_path).expect("snapshot");
            assert_eq!(entry.data["opencode"]["key"], "written");
            assert_eq!(entry.data["other"]["key"], "keep");
            assert_eq!(entry.revision, auth_file_revision(&auth_path));
            assert!(entry.reload.is_none(), "reload flight must settle");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn modify_failures_preserve_read_state_and_file() {
        let dir = temp_auth_dir("pi-auth-modify-failures");
        let auth_path = dir.join("auth.json");
        let lock_path = pi_auth_lock_path(&auth_path);
        let seeded = json!({"opencode": {"type": "api_key", "key": "seed"}});
        std::fs::write(&auth_path, seeded.to_string()).unwrap();
        assert_eq!(
            stored_auth_credential(&dir, "opencode").unwrap()["key"],
            "seed"
        );
        let (initial_data, initial_revision) = {
            let snapshots = AUTH_FILE_SNAPSHOTS.lock().unwrap();
            let entry = snapshots.get(&auth_path).expect("snapshot");
            (entry.data.clone(), entry.revision.clone())
        };

        // Malformed JSON rejects before invoking the modifier and preserves
        // both the file and the last valid snapshot.
        let malformed = r#"{"opencode":"#;
        std::fs::write(&auth_path, malformed).unwrap();
        let mut callback_called = false;
        let result = modify_auth_credential_with_lock_options(
            &auth_path,
            "opencode",
            |_| {
                callback_called = true;
                Ok(Some(json!({"type": "api_key", "key": "never"})))
            },
            auth_lock_test_options(100),
        );
        assert!(result.is_err());
        assert!(!callback_called);
        assert_eq!(std::fs::read_to_string(&auth_path).unwrap(), malformed);
        assert!(!lock_path.exists());

        // A `null` root throws upstream property lookup before the modifier runs.
        callback_called = false;
        std::fs::write(&auth_path, "null").unwrap();
        let result = modify_auth_credential_with_lock_options(
            &auth_path,
            "opencode",
            |_| {
                callback_called = true;
                Ok(Some(json!({"type": "api_key", "key": "never"})))
            },
            auth_lock_test_options(100),
        );
        assert!(result.is_err());
        assert!(!callback_called);
        assert_eq!(std::fs::read_to_string(&auth_path).unwrap(), "null");
        assert!(!lock_path.exists());

        // A modifier failure leaves the file untouched and does not refresh
        // the cached snapshot with the rejected read.
        std::fs::write(&auth_path, seeded.to_string()).unwrap();
        let result = modify_auth_credential_with_lock_options(
            &auth_path,
            "opencode",
            |current| {
                assert_eq!(current.unwrap()["key"], "seed");
                Err(())
            },
            auth_lock_test_options(100),
        );
        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(&auth_path).unwrap(),
            seeded.to_string()
        );
        assert!(!lock_path.exists());

        // A read failure (auth.json replaced by a directory) rejects before
        // the modifier and preserves the cached snapshot.
        std::fs::remove_file(&auth_path).unwrap();
        std::fs::create_dir(&auth_path).unwrap();
        callback_called = false;
        let result = modify_auth_credential_with_lock_options(
            &auth_path,
            "opencode",
            |_| {
                callback_called = true;
                Ok(Some(json!({"type": "api_key", "key": "never"})))
            },
            auth_lock_test_options(100),
        );
        assert!(result.is_err());
        assert!(!callback_called);
        assert!(!lock_path.exists());
        {
            let snapshots = AUTH_FILE_SNAPSHOTS.lock().unwrap();
            let entry = snapshots.get(&auth_path).expect("snapshot");
            assert_eq!(entry.data, initial_data);
            assert_eq!(entry.revision, initial_revision);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn modify_handles_array_and_primitive_roots_like_pi_1_4_0() {
        let dir = temp_auth_dir("pi-auth-modify-roots");
        let auth_path = dir.join("auth.json");
        let lock_path = pi_auth_lock_path(&auth_path);
        let element = json!({"type": "api_key", "key": "element"});

        // JSON arrays expose numeric indices and `length`; ordinary provider
        // ids read as undefined, and writes spread the array into an object.
        std::fs::write(&auth_path, json!([element]).to_string()).unwrap();
        let result = modify_auth_credential_with_lock_options(
            &auth_path,
            "0",
            |current| {
                assert_eq!(current.unwrap()["key"], "element");
                Ok(None)
            },
            auth_lock_test_options(100),
        )
        .expect("array index no-op")
        .expect("array element");
        assert_eq!(result["key"], "element");
        {
            let snapshots = AUTH_FILE_SNAPSHOTS.lock().unwrap();
            let entry = snapshots.get(&auth_path).expect("array snapshot");
            assert_eq!(entry.data[0]["key"], "element");
            assert_eq!(entry.revision, auth_file_revision(&auth_path));
        }
        let result = modify_auth_credential_with_lock_options(
            &auth_path,
            "length",
            |current| {
                assert_eq!(current, Some(&json!(1)));
                Ok(None)
            },
            auth_lock_test_options(100),
        )
        .expect("array length no-op");
        assert_eq!(result, Some(json!(1)));
        let written = modify_auth_credential_with_lock_options(
            &auth_path,
            "opencode",
            |current| {
                assert!(current.is_none());
                Ok(Some(json!({"type": "api_key", "key": "from-array"})))
            },
            auth_lock_test_options(100),
        )
        .expect("array write")
        .expect("array credential");
        assert_eq!(written["key"], "from-array");
        let merged: Value =
            serde_json::from_str(&std::fs::read_to_string(&auth_path).unwrap()).unwrap();
        assert_eq!(merged["0"]["key"], "element");
        assert_eq!(merged["opencode"]["key"], "from-array");
        assert!(merged.get("length").is_none());

        // Primitive JSON roots have no provider properties but spread into
        // object properties when a credential is written.
        std::fs::write(&auth_path, "\"ab\"").unwrap();
        let result = modify_auth_credential_with_lock_options(
            &auth_path,
            "length",
            |current| {
                assert_eq!(current, Some(&json!(2)));
                Ok(None)
            },
            auth_lock_test_options(100),
        )
        .expect("string length no-op");
        assert_eq!(result, Some(json!(2)));
        let written = modify_auth_credential_with_lock_options(
            &auth_path,
            "opencode",
            |current| {
                assert!(current.is_none());
                Ok(Some(json!({"type": "api_key", "key": "from-string"})))
            },
            auth_lock_test_options(100),
        )
        .expect("string write")
        .expect("string credential");
        assert_eq!(written["key"], "from-string");
        let merged: Value =
            serde_json::from_str(&std::fs::read_to_string(&auth_path).unwrap()).unwrap();
        assert_eq!(merged["0"], "a");
        assert_eq!(merged["1"], "b");
        assert_eq!(merged["opencode"]["key"], "from-string");
        assert!(merged.get("length").is_none());

        std::fs::write(&auth_path, "5").unwrap();
        let written = modify_auth_credential_with_lock_options(
            &auth_path,
            "opencode",
            |current| {
                assert!(current.is_none());
                Ok(Some(json!({"type": "api_key", "key": "from-number"})))
            },
            auth_lock_test_options(100),
        )
        .expect("number write")
        .expect("number credential");
        assert_eq!(written["key"], "from-number");
        let merged: Value =
            serde_json::from_str(&std::fs::read_to_string(&auth_path).unwrap()).unwrap();
        assert_eq!(merged["opencode"]["key"], "from-number");
        assert_eq!(merged.as_object().unwrap().len(), 1);
        assert!(!lock_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
