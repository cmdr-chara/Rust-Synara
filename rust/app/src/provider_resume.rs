//! Resume-cursor fallback for imported external provider sessions.
//! `orchestration.importThread` binds a provider-native cursor in
//! `provider_session_runtime`; runners prefer their live projected provider
//! thread id and use this only when no live session has been recorded yet.

use serde_json::{Map, Value, json};

fn cursor_string(cursor: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        cursor
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

pub(crate) fn session_id_from_cursor(provider: &str, cursor_json: &str) -> Option<String> {
    let cursor = serde_json::from_str::<Value>(cursor_json).ok()?;
    match provider {
        "opencode" => cursor_string(&cursor, &["openCodeSessionId"]),
        "omp" | "droid" => cursor_string(&cursor, &["sessionId"]),
        "codex" | "claude" | "claudeAgent" => cursor_string(&cursor, &["resume", "threadId"]),
        _ => cursor_string(
            &cursor,
            &["resume", "threadId", "sessionId", "openCodeSessionId"],
        ),
    }
}

pub(crate) fn imported_session_id(
    conn: &rusqlite::Connection,
    thread_id: &str,
    provider: &str,
) -> Option<String> {
    let (cursor_json, runtime_payload, provider_instance_id, provider_name): (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT resume_cursor_json, runtime_payload_json, provider_instance_id, provider_name \
             FROM provider_session_runtime WHERE thread_id = ?1",
            rusqlite::params![thread_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .ok()?;
    let cursor_json = cursor_json?;
    if provider == "codex" {
        let payload = runtime_payload
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
        let persisted_identity = payload
            .as_ref()
            .and_then(|value| value.get("continuationIdentity"))
            .and_then(Value::as_str);
        let current_identity = current_codex_continuation_identity(
            conn,
            thread_id,
            runtime_payload.as_deref(),
            provider_instance_id.as_deref(),
        );
        if !codex_cursor_compatible(persisted_identity, current_identity.as_deref()) {
            return None;
        }
    } else if provider == "claudeAgent" {
        let payload = runtime_payload
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
        let launch = current_claude_launch(
            conn,
            thread_id,
            runtime_payload.as_deref(),
            provider_instance_id.as_deref(),
        );
        if !claude_cursor_compatible(payload.as_ref(), provider_name.as_deref(), launch.as_ref()) {
            return None;
        }
    }
    session_id_from_cursor(provider, &cursor_json)
}

struct CurrentClaudeLaunch {
    binding_instance_id: String,
    instance_id: String,
    identity: Option<String>,
    options: Option<Value>,
}

fn current_claude_launch(
    conn: &rusqlite::Connection,
    thread_id: &str,
    runtime_payload: Option<&str>,
    provider_instance_id: Option<&str>,
) -> Option<CurrentClaudeLaunch> {
    let settings = crate::server_settings::current();
    let model_selection_raw: Option<String> = conn
        .query_row(
            "SELECT model_selection_json FROM projection_threads WHERE thread_id = ?1",
            rusqlite::params![thread_id],
            |row| row.get(0),
        )
        .ok()
        .flatten();
    let model_selection = model_selection_raw
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let payload = runtime_payload.and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let non_empty = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let stored_instance_id = non_empty(provider_instance_id)
        .or_else(|| {
            payload
                .as_ref()
                .and_then(|value| value.get("providerInstanceId"))
                .and_then(Value::as_str)
                .and_then(|value| non_empty(Some(value)))
        })
        .or_else(|| {
            payload
                .as_ref()
                .and_then(|value| value.pointer("/modelSelection/instanceId"))
                .and_then(Value::as_str)
                .and_then(|value| non_empty(Some(value)))
        })
        .or_else(|| {
            model_selection
                .as_ref()
                .and_then(|value| value.get("instanceId"))
                .and_then(Value::as_str)
                .and_then(|value| non_empty(Some(value)))
        });
    let binding_instance_id =
        stored_instance_id.unwrap_or_else(|| "claudeAgent".to_string());
    let instance = crate::provider_instances::resolve_instance(
        &settings,
        Some(&binding_instance_id),
        Some("claudeAgent"),
    )?;
    if instance.driver != "claudeAgent" {
        return None;
    }
    Some(claude_launch_for_instance(
        &instance,
        binding_instance_id,
    ))
}

fn claude_launch_for_options(
    instance: &crate::provider_instances::ResolvedInstance,
    binding_instance_id: String,
    options: Option<Value>,
) -> CurrentClaudeLaunch {
    let base_env: Vec<(String, String)> = std::env::vars().collect();
    let home_dir = crate::server_lifecycle::canonical_workspace_roots()
        .0
        .to_string_lossy()
        .into_owned();
    let identity = Some(crate::usage_limit_binding::claude_continuation_identity(
        crate::usage_limit_binding::current_platform(),
        &base_env,
        &home_dir,
        options.as_ref(),
    ));
    CurrentClaudeLaunch {
        binding_instance_id,
        instance_id: instance.instance_id.clone(),
        identity,
        options,
    }
}

/// The launch snapshot upstream compares when an ordinary Claude thread resumes
/// a persisted native cursor. `binding_instance_id` is the account recorded on
/// the binding, while the instance supplies the currently resolved launch.
fn claude_launch_for_instance(
    instance: &crate::provider_instances::ResolvedInstance,
    binding_instance_id: String,
) -> CurrentClaudeLaunch {
    let options = crate::usage_limit_binding::claude_provider_start_options(instance);
    claude_launch_for_options(instance, binding_instance_id, options)
}

/// Upstream `persistedContinuationMatchesLaunch` / `persistedLaunchMatchesExactly`
/// for an ordinary (non-imported) Claude binding: the recorded account id, the
/// continuation-owning launch options, and the credentials fingerprint must all
/// still describe the currently resolved instance. The persisted options are
/// sanitized again because the row never contains runtime environment values.
pub(crate) fn persisted_claude_binding_compatible(
    payload: Option<&Value>,
    runtime_provider_name: Option<&str>,
    stored_instance_id: Option<&str>,
    persisted_binding_matches_request: bool,
    instance: &crate::provider_instances::ResolvedInstance,
) -> bool {
    if instance.driver != "claudeAgent" {
        return false;
    }
    let binding_instance_id = stored_instance_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| instance.instance_id.clone());
    let persisted_options = persisted_binding_matches_request
        .then(|| persisted_provider_options(payload))
        .flatten();
    let options = resolved_provider_options_for_target(instance, persisted_options);
    let launch = claude_launch_for_options(instance, binding_instance_id, options);
    claude_cursor_compatible(payload, runtime_provider_name, Some(&launch))
}

fn persisted_claude_launch_matches(
    payload: Option<&Value>,
    runtime_provider_name: Option<&str>,
    launch: &CurrentClaudeLaunch,
) -> bool {
    if runtime_provider_name != Some("claudeAgent")
        || launch.binding_instance_id != launch.instance_id
    {
        return false;
    }
    let persisted_options = payload
        .and_then(|value| value.get("providerOptions"))
        .filter(|value| value.is_object());
    let persisted_redacted =
        persisted_options.map(crate::orchestration_engine::sanitize_provider_options);
    let current_redacted = launch
        .options
        .as_ref()
        .map(crate::orchestration_engine::sanitize_provider_options);
    if crate::usage_limit_binding::claude_continuation_owning_options(persisted_redacted.as_ref())
        != crate::usage_limit_binding::claude_continuation_owning_options(current_redacted.as_ref())
    {
        return false;
    }
    let persisted_fingerprint = payload
        .and_then(|value| value.get("providerOptionsCredentialsFingerprint"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let current_fingerprint = crate::usage_limit_binding::credentials_fingerprint_for_provider(
        "claudeAgent",
        launch.options.as_ref(),
    );
    persisted_fingerprint == current_fingerprint.as_deref()
}

/// Details of an ordinary model-selection change that would abandon a
/// protected Claude/Codex native continuation. Mirrors the rejection shape of
/// upstream `incompatibleContinuationMessage`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProtectedContinuationConflict {
    pub previous_provider: String,
    pub previous_instance_id: String,
    pub next_provider: String,
    pub next_instance_id: String,
}

fn uses_protected_native_continuation(provider: &str) -> bool {
    provider == "codex" || provider == "claudeAgent"
}

fn owned_payload_string(payload: Option<&Value>, key: &str) -> Option<String> {
    payload
        .and_then(|value| value.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn provider_instance_id_from_payload(payload: Option<&Value>) -> Option<String> {
    if let Some(instance_id) = owned_payload_string(payload, "providerInstanceId") {
        return Some(instance_id);
    }
    let selection = payload
        .and_then(|value| value.get("modelSelection"))
        .and_then(Value::as_object)?;
    selection
        .get("instanceId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            selection
                .get("provider")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        })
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

/// Upstream `providerStartOptionsFromInstance` for `codex`, reduced to the
/// launch fields that own the native session store.
fn codex_provider_start_options(
    instance: &crate::provider_instances::ResolvedInstance,
) -> Option<Value> {
    if instance.driver != "codex" {
        return None;
    }
    let config = &instance.config;
    let config_string = |key: &str| {
        config
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let profile_dir = config_string("profileDir").unwrap_or_default();
    let environment = provider_environment_option_from_instance(instance);
    let binary_path = normalized_binary_path_override_for_driver(
        "codex",
        config.get("binaryPath").and_then(Value::as_str),
    );
    let home_path = config_string("homePath").or_else(|| {
        (!profile_dir.is_empty()).then_some(profile_dir)
    });
    let shadow_home_path = config_string("shadowHomePath");
    let account_id = config_string("accountId").or_else(|| {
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

fn target_provider_start_options(
    instance: &crate::provider_instances::ResolvedInstance,
) -> Option<Value> {
    match instance.driver.as_str() {
        "claudeAgent" => {
            crate::usage_limit_binding::claude_provider_start_options(instance)
        }
        "codex" => codex_provider_start_options(instance),
        _ => None,
    }
}

fn persisted_provider_options(payload: Option<&Value>) -> Option<&Value> {
    payload
        .and_then(|value| value.get("providerOptions"))
        .filter(|value| value.is_object())
}

/// Upstream `mergeProviderStartOptions` with instance precedence: the
/// configured instance options overlay persisted/caller options provider by
/// provider, so overlapping keys take the instance value while extra persisted
/// keys survive.
fn merge_provider_start_options(
    base: Option<&Value>,
    overlay: Option<&Value>,
) -> Option<Value> {
    match (base, overlay) {
        (None, None) => None,
        (Some(base), None) => Some(base.clone()),
        (None, Some(overlay)) => Some(overlay.clone()),
        (Some(base), Some(overlay)) => {
            let base_obj = base.as_object();
            let overlay_obj = overlay.as_object();
            let mut merged = Map::new();
            for provider in crate::provider_instances::BUILT_IN_PROVIDER_KINDS {
                let base_options = base_obj
                    .and_then(|map| map.get(*provider))
                    .and_then(Value::as_object);
                let overlay_options = overlay_obj
                    .and_then(|map| map.get(*provider))
                    .and_then(Value::as_object);
                if base_options.is_none() && overlay_options.is_none() {
                    continue;
                }
                let mut options = Map::new();
                if let Some(base_options) = base_options {
                    for (key, value) in base_options {
                        options.insert(key.clone(), value.clone());
                    }
                }
                if let Some(overlay_options) = overlay_options {
                    for (key, value) in overlay_options {
                        options.insert(key.clone(), value.clone());
                    }
                }
                merged.insert((*provider).to_string(), Value::Object(options));
            }
            Some(Value::Object(merged))
        }
    }
}

pub(crate) fn resolved_provider_options_for_target(
    target: &crate::provider_instances::ResolvedInstance,
    persisted_options: Option<&Value>,
) -> Option<Value> {
    let configured = target_provider_start_options(target);
    if target.driver == "pi" {
        configured
    } else {
        merge_provider_start_options(persisted_options, configured.as_ref())
    }
}

fn continuation_owning_provider_options(
    provider: &str,
    options: Option<&Value>,
) -> Option<Value> {
    if provider == "claudeAgent" {
        return crate::usage_limit_binding::claude_continuation_owning_options(options);
    }
    options.and_then(|value| value.get(provider)).cloned()
}

fn provider_start_options_equal_for_target(
    provider: &str,
    payload: Option<&Value>,
    target_options: Option<&Value>,
) -> bool {
    let persisted_options = persisted_provider_options(payload);
    let persisted_redacted =
        persisted_options.map(crate::orchestration_engine::sanitize_provider_options);
    let target_redacted = target_options
        .map(crate::orchestration_engine::sanitize_provider_options);
    if continuation_owning_provider_options(provider, persisted_redacted.as_ref())
        != continuation_owning_provider_options(provider, target_redacted.as_ref())
    {
        return false;
    }
    let persisted_fingerprint = payload
        .and_then(|value| value.get("providerOptionsCredentialsFingerprint"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let target_fingerprint = crate::usage_limit_binding::credentials_fingerprint_for_provider(
        provider,
        target_options,
    );
    persisted_fingerprint == target_fingerprint.as_deref()
}

fn persisted_launch_matches_target_exactly(
    binding_provider: &str,
    binding_instance_id: &str,
    payload: Option<&Value>,
    target_provider: &str,
    target_instance_id: &str,
    target_options: Option<&Value>,
) -> bool {
    binding_provider == target_provider
        && binding_instance_id == target_instance_id
        && provider_start_options_equal_for_target(binding_provider, payload, target_options)
}

fn codex_target_instance_from_options(
    target: &crate::provider_instances::ResolvedInstance,
    options: Option<&Value>,
) -> crate::provider_instances::ResolvedInstance {
    let codex = options
        .and_then(|value| value.get("codex"))
        .and_then(Value::as_object);
    let mut config = Map::new();
    for key in ["homePath", "shadowHomePath", "accountId"] {
        if let Some(value) = codex
            .and_then(|map| map.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            config.insert(key.to_string(), json!(value));
        }
    }
    let mut environment = Vec::new();
    let mut has_environment = false;
    if let Some(raw_environment) = codex.and_then(|map| map.get("environment")) {
        has_environment = true;
        if let Some(map) = raw_environment.as_object() {
            for (key, value) in map {
                if let Some(value) = value.as_str() {
                    environment.push((key.clone(), value.to_string()));
                }
            }
        }
    }
    crate::provider_instances::ResolvedInstance {
        instance_id: target.instance_id.clone(),
        driver: "codex".to_string(),
        display_name: target.display_name.clone(),
        enabled: target.enabled,
        is_default: target.is_default,
        config: Value::Object(config),
        environment,
        has_environment,
    }
}

fn current_continuation_identity_for_target(
    target: &crate::provider_instances::ResolvedInstance,
    target_options: Option<&Value>,
    platform: &str,
    base_env: &[(String, String)],
    home_dir: &str,
) -> Option<String> {
    match target.driver.as_str() {
        "claudeAgent" => Some(crate::usage_limit_binding::claude_continuation_identity(
            platform,
            base_env,
            home_dir,
            target_options,
        )),
        "codex" => {
            let instance = codex_target_instance_from_options(target, target_options);
            crate::usage_limit_binding::codex_continuation_identity_for_instance(
                platform, base_env, home_dir, &instance,
            )
        }
        _ => None,
    }
}

/// Upstream `persistedContinuationMatchesLaunch` for the target instance the
/// model selection would resolve to.
fn persisted_continuation_matches_target(
    binding_provider: &str,
    binding_instance_id: &str,
    payload: Option<&Value>,
    target_provider: &str,
    target_instance_id: &str,
    target_options: Option<&Value>,
    current_identity: Option<&str>,
) -> bool {
    if binding_provider != target_provider {
        return false;
    }
    let persisted_identity = payload
        .and_then(|value| value.get("continuationIdentity"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    if let Some(persisted_identity) = persisted_identity {
        if current_identity == Some(persisted_identity) {
            return target_provider != "claudeAgent"
                || persisted_launch_matches_target_exactly(
                    binding_provider,
                    binding_instance_id,
                    payload,
                    target_provider,
                    target_instance_id,
                    target_options,
                );
        }
        return target_provider == "codex"
            && crate::usage_limit_binding::codex_shared_continuation_identity_is_safe_migration(
                persisted_identity,
                current_identity,
            );
    }
    if target_provider == "codex"
        && current_identity
            .and_then(crate::usage_limit_binding::parse_codex_shared_continuation_identity)
            .is_some()
    {
        return false;
    }
    persisted_launch_matches_target_exactly(
        binding_provider,
        binding_instance_id,
        payload,
        target_provider,
        target_instance_id,
        target_options,
    )
}

fn persisted_resume_cursor_present(cursor_json: Option<&str>) -> bool {
    let Some(raw) = cursor_json.map(str::trim).filter(|value| !value.is_empty()) else {
        return false;
    };
    serde_json::from_str::<Value>(raw)
        .map(|value| !value.is_null())
        .unwrap_or(true)
}

/// Reject an ordinary model-selection change that would silently move a thread
/// off a protected Claude/Codex native continuation. Mirrors upstream
/// `ProviderService.startSession`'s protected-continuation guard while leaving
/// explicit handoffs (abandonment) to the caller.
pub(crate) fn protected_continuation_conflict(
    conn: &rusqlite::Connection,
    thread_id: &str,
    next_model_selection: &Value,
) -> Option<ProtectedContinuationConflict> {
    let next = next_model_selection.as_object()?;
    let next_provider = next
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)?;
    let next_instance_id = next
        .get("instanceId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| next_provider.clone());

    let row: Option<(String, Option<String>, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT provider_name, provider_instance_id, resume_cursor_json, runtime_payload_json \
             FROM provider_session_runtime WHERE thread_id = ?1",
            rusqlite::params![thread_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .ok();
    let (binding_provider, stored_instance_id, cursor_json, payload_json) = row?;
    let binding_provider = binding_provider.trim().to_string();
    if binding_provider.is_empty() {
        return None;
    }
    let payload = payload_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    if payload
        .as_ref()
        .and_then(|value| value.get("continuationResetRequested"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return None;
    }
    let stored_instance_id = stored_instance_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let persisted_request_instance_id = stored_instance_id
        .clone()
        .or_else(|| owned_payload_string(payload.as_ref(), "providerInstanceId"))
        .unwrap_or_else(|| binding_provider.clone());
    let previous_instance_id = stored_instance_id
        .or_else(|| provider_instance_id_from_payload(payload.as_ref()))
        .unwrap_or_else(|| binding_provider.clone());
    let requested_instance_id = next_instance_id;

    let settings = crate::server_settings::current();
    let resolved_target = crate::provider_instances::resolve_instance(
        &settings,
        Some(requested_instance_id.as_str()),
        Some(next_provider.as_str()),
    );
    let target_provider = resolved_target
        .as_ref()
        .map(|instance| instance.driver.clone())
        .unwrap_or_else(|| next_provider.clone());
    let next_instance_id = resolved_target
        .as_ref()
        .map(|instance| instance.instance_id.clone())
        .unwrap_or_else(|| requested_instance_id.clone());
    if !uses_protected_native_continuation(&binding_provider)
        && !uses_protected_native_continuation(&target_provider)
    {
        return None;
    }

    let persisted_binding_matches_request = binding_provider == next_provider
        && persisted_request_instance_id == requested_instance_id;
    let persisted_options = persisted_binding_matches_request
        .then(|| persisted_provider_options(payload.as_ref()))
        .flatten();
    let target_options = resolved_target
        .as_ref()
        .and_then(|target| resolved_provider_options_for_target(target, persisted_options));

    let has_available_resume_cursor = persisted_resume_cursor_present(cursor_json.as_deref());
    let base_env: Vec<(String, String)> = std::env::vars().collect();
    let home_dir = crate::server_lifecycle::canonical_workspace_roots()
        .0
        .to_string_lossy()
        .into_owned();
    let platform = crate::usage_limit_binding::current_platform();
    let current_identity = resolved_target.as_ref().and_then(|target| {
        if binding_provider != target.driver {
            return None;
        }
        current_continuation_identity_for_target(
            target,
            target_options.as_ref(),
            platform,
            &base_env,
            &home_dir,
        )
    });
    let exact_launch_match = resolved_target.as_ref().is_some_and(|target| {
        persisted_launch_matches_target_exactly(
            &binding_provider,
            &previous_instance_id,
            payload.as_ref(),
            &target.driver,
            &target.instance_id,
            target_options.as_ref(),
        )
    });
    let continuation_compatible = resolved_target.as_ref().is_some_and(|target| {
        persisted_continuation_matches_target(
            &binding_provider,
            &previous_instance_id,
            payload.as_ref(),
            &target.driver,
            &target.instance_id,
            target_options.as_ref(),
            current_identity.as_deref(),
        )
    });
    let incompatible = if has_available_resume_cursor {
        !continuation_compatible
    } else {
        !exact_launch_match
    };
    incompatible.then(|| ProtectedContinuationConflict {
        previous_provider: binding_provider,
        previous_instance_id,
        next_provider: target_provider,
        next_instance_id,
    })
}

fn claude_cursor_compatible(
    payload: Option<&Value>,
    runtime_provider_name: Option<&str>,
    launch: Option<&CurrentClaudeLaunch>,
) -> bool {
    if runtime_provider_name != Some("claudeAgent") {
        return false;
    }
    let persisted_identity = payload
        .and_then(|value| value.get("continuationIdentity"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let launch_matches = launch
        .map(|launch| persisted_claude_launch_matches(payload, runtime_provider_name, launch))
        .unwrap_or(false);
    match persisted_identity {
        Some(persisted) => {
            launch
                .and_then(|launch| launch.identity.as_deref())
                .is_some_and(|current| current == persisted)
                && launch_matches
        }
        None => launch_matches,
    }
}

fn current_codex_continuation_identity(
    conn: &rusqlite::Connection,
    thread_id: &str,
    runtime_payload: Option<&str>,
    provider_instance_id: Option<&str>,
) -> Option<String> {
    let settings = crate::server_settings::current();
    let model_selection_raw: Option<String> = conn
        .query_row(
            "SELECT model_selection_json FROM projection_threads WHERE thread_id = ?1",
            rusqlite::params![thread_id],
            |row| row.get(0),
        )
        .ok()
        .flatten();
    let model_selection = model_selection_raw
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let payload = runtime_payload.and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let non_empty = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let instance_id = non_empty(provider_instance_id)
        .or_else(|| {
            payload
                .as_ref()
                .and_then(|value| value.get("providerInstanceId"))
                .and_then(Value::as_str)
                .and_then(|value| non_empty(Some(value)))
        })
        .or_else(|| {
            payload
                .as_ref()
                .and_then(|value| value.pointer("/modelSelection/instanceId"))
                .and_then(Value::as_str)
                .and_then(|value| non_empty(Some(value)))
        })
        .or_else(|| {
            model_selection
                .as_ref()
                .and_then(|value| value.get("instanceId"))
                .and_then(Value::as_str)
                .and_then(|value| non_empty(Some(value)))
        });
    let instance = crate::provider_instances::resolve_instance(
        &settings,
        instance_id.as_deref(),
        Some("codex"),
    )?;
    if instance.driver != "codex" {
        return None;
    }
    let base_env: Vec<(String, String)> = std::env::vars().collect();
    let home_dir = crate::server_lifecycle::canonical_workspace_roots()
        .0
        .to_string_lossy()
        .into_owned();
    crate::usage_limit_binding::codex_continuation_identity_for_instance(
        crate::usage_limit_binding::current_platform(),
        &base_env,
        &home_dir,
        &instance,
    )
}

fn codex_cursor_compatible(
    persisted_identity: Option<&str>,
    current_identity: Option<&str>,
) -> bool {
    if let Some(persisted) = persisted_identity.filter(|value| !value.is_empty()) {
        if current_identity == Some(persisted) {
            return true;
        }
        return current_identity.is_some_and(|current| {
            crate::usage_limit_binding::codex_shared_continuation_identity_is_safe_migration(
                persisted,
                Some(current),
            )
        });
    }
    !current_identity
        .and_then(crate::usage_limit_binding::parse_codex_shared_continuation_identity)
        .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_cursor_compatibility_matches_upstream_identity_rules() {
        let generation = "123e4567-e89b-42d3-a456-426614174000";
        let shared = format!("codex:shared-v2:{generation}:/source");
        let overlay = "codex:overlay-v1:/overlay".to_string();
        assert!(codex_cursor_compatible(Some(&shared), Some(&shared)));
        assert!(!codex_cursor_compatible(Some(&shared), Some(&overlay)));
        assert!(codex_cursor_compatible(
            Some("codex:shared-v1:/source"),
            Some(&shared),
        ));
        assert!(!codex_cursor_compatible(
            Some("codex:shared-v1:/source"),
            Some(&format!("codex:import-v1:{generation}:/source")),
        ));
        assert!(!codex_cursor_compatible(None, Some(&shared)));
        assert!(codex_cursor_compatible(None, Some(&overlay)));
        assert!(codex_cursor_compatible(None, None));
        assert!(!codex_cursor_compatible(Some(&overlay), Some(&shared)));
    }

    #[test]
    fn claude_cursor_compatibility_matches_upstream_identity_and_launch_rules() {
        let identity = "claudeAgent:/home/user/.claude";
        let launch = CurrentClaudeLaunch {
            binding_instance_id: "claudeAgent".to_string(),
            instance_id: "claudeAgent".to_string(),
            identity: Some(identity.to_string()),
            options: None,
        };
        let matching = serde_json::json!({"continuationIdentity": identity});
        assert!(claude_cursor_compatible(
            Some(&matching),
            Some("claudeAgent"),
            Some(&launch)
        ));
        assert!(claude_cursor_compatible(
            Some(&serde_json::json!({})),
            Some("claudeAgent"),
            Some(&launch)
        ));
        assert!(!claude_cursor_compatible(
            Some(&matching),
            Some("codex"),
            Some(&launch)
        ));

        let mismatched = CurrentClaudeLaunch {
            binding_instance_id: "claudeAgent".to_string(),
            instance_id: "claudeAgent".to_string(),
            identity: Some("claudeAgent:/other/.claude".to_string()),
            options: None,
        };
        assert!(!claude_cursor_compatible(
            Some(&matching),
            Some("claudeAgent"),
            Some(&mismatched)
        ));

        let wrong_instance = CurrentClaudeLaunch {
            binding_instance_id: "claude_work".to_string(),
            instance_id: "claudeAgent".to_string(),
            identity: Some(identity.to_string()),
            options: None,
        };
        assert!(!claude_cursor_compatible(
            Some(&matching),
            Some("claudeAgent"),
            Some(&wrong_instance)
        ));

        let home_options = Some(serde_json::json!({
            "claudeAgent": {"homePath": "/a", "environment": {}}
        }));
        let launch_with_home = CurrentClaudeLaunch {
            binding_instance_id: "claudeAgent".to_string(),
            instance_id: "claudeAgent".to_string(),
            identity: Some(identity.to_string()),
            options: home_options.clone(),
        };
        let same_launch = serde_json::json!({
            "continuationIdentity": identity,
            "providerOptions": {
                "claudeAgent": {
                    "homePath": "/a",
                    "environment": {},
                    "enableArtifacts": true,
                    "binaryPath": "claude"
                }
            }
        });
        assert!(claude_cursor_compatible(
            Some(&same_launch),
            Some("claudeAgent"),
            Some(&launch_with_home)
        ));
        let changed_home = serde_json::json!({
            "continuationIdentity": identity,
            "providerOptions": {"claudeAgent": {"homePath": "/b"}}
        });
        assert!(!claude_cursor_compatible(
            Some(&changed_home),
            Some("claudeAgent"),
            Some(&launch_with_home)
        ));
        assert!(!claude_cursor_compatible(
            Some(&serde_json::json!({"providerOptions": {"claudeAgent": {"homePath": "/a"}}})),
            Some("claudeAgent"),
            Some(&launch_with_home)
        ));
        let wrong_fingerprint = serde_json::json!({
            "continuationIdentity": identity,
            "providerOptions": {"claudeAgent": {"homePath": "/a", "environment": {}}},
            "providerOptionsCredentialsFingerprint": "different"
        });
        assert!(!claude_cursor_compatible(
            Some(&wrong_fingerprint),
            Some("claudeAgent"),
            Some(&launch_with_home)
        ));

        let custom_binary = serde_json::json!({
            "continuationIdentity": identity,
            "providerOptions": {
                "claudeAgent": {"homePath": "/a", "environment": {}, "binaryPath": "/custom/claude"}
            }
        });
        assert!(!claude_cursor_compatible(
            Some(&custom_binary),
            Some("claudeAgent"),
            Some(&launch_with_home)
        ));
    }

    #[test]
    fn parses_provider_cursor_shapes() {
        assert_eq!(
            session_id_from_cursor("opencode", r#"{"openCodeSessionId":"oc-1"}"#),
            Some("oc-1".to_string())
        );
        assert_eq!(
            session_id_from_cursor("omp", r#"{"schemaVersion":1,"sessionId":"omp-1"}"#),
            Some("omp-1".to_string())
        );
        assert_eq!(
            session_id_from_cursor("claudeAgent", r#"{"resume":"claude-1"}"#),
            Some("claude-1".to_string())
        );
        assert_eq!(
            session_id_from_cursor("opencode", r#"{"resume":"wrong"}"#),
            None
        );
    }
}
