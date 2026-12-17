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
    let (cursor_json, runtime_payload, provider_instance_id): (
        Option<String>,
        Option<String>,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT resume_cursor_json, runtime_payload_json, provider_instance_id \
             FROM provider_session_runtime WHERE thread_id = ?1",
            rusqlite::params![thread_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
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
    }
    session_id_from_cursor(provider, &cursor_json)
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
