//! Resume-cursor fallback for imported external provider sessions.
//! `orchestration.importThread` binds a provider-native cursor in
//! `provider_session_runtime`; runners prefer their live projected provider
//! thread id and use this only when no live session has been recorded yet.

use serde_json::Value;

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

/// The launch snapshot upstream compares when an ordinary Claude thread resumes
/// a persisted native cursor. `binding_instance_id` is the account recorded on
/// the binding, while the instance supplies the currently resolved launch.
fn claude_launch_for_instance(
    instance: &crate::provider_instances::ResolvedInstance,
    binding_instance_id: String,
) -> CurrentClaudeLaunch {
    let base_env: Vec<(String, String)> = std::env::vars().collect();
    let home_dir = crate::server_lifecycle::canonical_workspace_roots()
        .0
        .to_string_lossy()
        .into_owned();
    let identity = crate::usage_limit_binding::claude_continuation_identity_for_instance(
        crate::usage_limit_binding::current_platform(),
        &base_env,
        &home_dir,
        instance,
    );
    let options = crate::usage_limit_binding::claude_provider_start_options(instance);
    CurrentClaudeLaunch {
        binding_instance_id,
        instance_id: instance.instance_id.clone(),
        identity,
        options,
    }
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
    let launch = claude_launch_for_instance(instance, binding_instance_id);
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
