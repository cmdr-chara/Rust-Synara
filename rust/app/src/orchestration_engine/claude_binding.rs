use super::{
    Connection, Map, OptionalExtension, Value, WsErr, err, json, params, sanitize_provider_options,
};

/// Result of synchronizing an ordinary Claude thread launch with its durable
/// provider runtime binding. `NotApplicable` means the thread is not launching
/// a Claude instance; `Authoritative` means the binding row now owns the launch
/// and carries the compatible native cursor (if any).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeRuntimeBinding {
    NotApplicable,
    Authoritative(Option<String>),
}

fn claude_binding_instance(
    settings: &Value,
    model_selection: Option<&Value>,
) -> Option<crate::provider_instances::ResolvedInstance> {
    let selection = model_selection?.as_object()?;
    let provider = selection
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("claudeAgent");
    if provider != "claudeAgent" {
        return None;
    }
    let instance_id = selection
        .get("instanceId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(provider);
    let instance = crate::provider_instances::resolve_instance(
        settings,
        Some(instance_id),
        Some("claudeAgent"),
    )?;
    (instance.driver == "claudeAgent").then_some(instance)
}

fn non_empty_string(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

pub(super) fn incompatible_continuation_message(
    thread_id: &str,
    previous_provider: &str,
    previous_instance_id: &str,
    next_provider: &str,
    next_instance_id: &str,
) -> String {
    format!(
        "Cannot continue thread '{thread_id}' from provider instance '{previous_instance_id}' \
         ({previous_provider}) with '{next_instance_id}' ({next_provider}) because their native \
         session storage is incompatible. Start a new thread or restore the original provider home."
    )
}

/// Persist the launch identity a normal Claude start owns, mirroring upstream
/// `toRuntimePayloadFromSession` with `launchOptionsAuthoritative: true`:
/// the continuation identity, sanitized continuation-owning provider options,
/// and credentials fingerprint are authoritative for this binding. An
/// incompatible persisted launch is rejected before it is overwritten, so a
/// changed home/config/credential set never inherits another store's cursor.
/// Runtime environment values are stripped before persistence and only the
/// opaque fingerprint can be stored for them.
pub(crate) fn synchronize_claude_launch_binding(
    conn: &Connection,
    thread_id: &str,
    model_selection: Option<&Value>,
    now: &str,
) -> Result<ClaudeRuntimeBinding, WsErr> {
    let settings = crate::server_settings::current();
    let Some(instance) = claude_binding_instance(&settings, model_selection) else {
        return Ok(ClaudeRuntimeBinding::NotApplicable);
    };

    let existing: Option<(
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = conn
        .query_row(
            "SELECT provider_name, adapter_key, runtime_mode, status, resume_cursor_json, \
                    provider_instance_id, runtime_payload_json \
             FROM provider_session_runtime WHERE thread_id = ?1",
            params![thread_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()
        .map_err(|error| err(format!("read provider session runtime: {error}")))?;

    let mut provider_changed = false;
    let mut existing_payload = Map::new();
    let mut existing_cursor_json: Option<String> = None;
    let mut stored_instance_id: Option<String> = None;
    let mut persisted_request_instance_id: Option<String> = None;
    let mut adapter_key = "claudeAgent".to_string();
    let mut runtime_mode = "full-access".to_string();
    let mut status = "stopped".to_string();
    if let Some((
        provider_name,
        row_adapter_key,
        row_runtime_mode,
        row_status,
        cursor_json,
        instance_id,
        payload_json,
    )) = existing
    {
        provider_changed = provider_name != "claudeAgent";
        let payload = payload_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        if provider_changed {
            // Upstream drops the previous provider's runtime payload and cursor
            // when the binding's driver changes; only the thread projection
            // fields survive.
            runtime_mode = row_runtime_mode;
            status = row_status;
        } else {
            adapter_key = row_adapter_key;
            runtime_mode = row_runtime_mode;
            status = row_status;
            let persisted_column_or_payload_id =
                non_empty_string(instance_id.as_deref()).or_else(|| {
                    non_empty_string(payload.get("providerInstanceId").and_then(Value::as_str))
                });
            persisted_request_instance_id = Some(
                persisted_column_or_payload_id
                    .clone()
                    .unwrap_or_else(|| provider_name.clone()),
            );
            stored_instance_id = persisted_column_or_payload_id.or_else(|| {
                non_empty_string(
                    payload
                        .get("modelSelection")
                        .and_then(Value::as_object)
                        .and_then(|selection| selection.get("instanceId"))
                        .and_then(Value::as_str),
                )
            });
            existing_cursor_json = non_empty_string(cursor_json.as_deref());
            existing_payload = payload;
        }
    }

    let persisted_binding_matches_request = !provider_changed
        && persisted_request_instance_id.as_deref() == Some(instance.instance_id.as_str());
    let has_persisted_launch = existing_payload.contains_key("continuationIdentity")
        || existing_payload.contains_key("providerOptions")
        || existing_payload.contains_key("providerOptionsCredentialsFingerprint");
    let has_cursor = existing_cursor_json.is_some();
    if !provider_changed && (has_persisted_launch || has_cursor) {
        let persisted_payload = Value::Object(existing_payload.clone());
        if !crate::provider_resume::persisted_claude_binding_compatible(
            Some(&persisted_payload),
            Some("claudeAgent"),
            stored_instance_id.as_deref(),
            persisted_binding_matches_request,
            &instance,
        ) {
            let previous_instance_id = stored_instance_id
                .as_deref()
                .unwrap_or(instance.instance_id.as_str());
            return Err(err(incompatible_continuation_message(
                thread_id,
                "claudeAgent",
                previous_instance_id,
                "claudeAgent",
                &instance.instance_id,
            )));
        }
    }

    let projection_session: Option<String> = conn
        .query_row(
            "SELECT provider_thread_id FROM projection_thread_sessions WHERE thread_id = ?1",
            params![thread_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|error| err(format!("read projected provider session: {error}")))?
        .flatten()
        .and_then(|value| non_empty_string(Some(&value)));

    // A binding without authoritative launch data is the legacy ordinary
    // session row. Its native cursor still lives in the projection, so the
    // first start after this upgrade migrates that cursor instead of silently
    // dropping the conversation.
    let mut resume_cursor_json = existing_cursor_json;
    if !provider_changed && !has_persisted_launch && resume_cursor_json.is_none() {
        if let Some(projection_session) = projection_session.as_deref() {
            resume_cursor_json = Some(json!({ "resume": projection_session }).to_string());
        }
    }
    let resume_session_id = resume_cursor_json
        .as_deref()
        .and_then(|raw| crate::provider_resume::session_id_from_cursor("claudeAgent", raw));

    let base_env: Vec<(String, String)> = std::env::vars().collect();
    let home_dir = crate::server_lifecycle::canonical_workspace_roots()
        .0
        .to_string_lossy()
        .into_owned();
    let persisted_options_seed = persisted_binding_matches_request
        .then(|| {
            existing_payload
                .get("providerOptions")
                .filter(|value| value.is_object())
        })
        .flatten();
    let options = crate::provider_resume::resolved_provider_options_for_target(
        &instance,
        persisted_options_seed,
    );
    let identity = Some(crate::usage_limit_binding::claude_continuation_identity(
        crate::usage_limit_binding::current_platform(),
        &base_env,
        &home_dir,
        options.as_ref(),
    ));
    let fingerprint = crate::usage_limit_binding::credentials_fingerprint_for_provider(
        "claudeAgent",
        options.as_ref(),
    );
    let persisted_options = options.as_ref().map(sanitize_provider_options);

    let mut payload = if provider_changed {
        Map::new()
    } else {
        existing_payload
    };
    // `launchOptionsAuthoritative` clears the previous launch instead of letting
    // it survive the runtime-payload merge.
    for key in [
        "continuationIdentity",
        "continuationResetRequested",
        "providerOptions",
        "providerOptionsCredentialsFingerprint",
    ] {
        payload.remove(key);
    }
    if let Some(identity) = identity {
        payload.insert("continuationIdentity".into(), Value::String(identity));
    }
    if let Some(persisted_options) = persisted_options {
        payload.insert("providerOptions".into(), persisted_options);
    }
    if let Some(fingerprint) = fingerprint {
        payload.insert(
            "providerOptionsCredentialsFingerprint".into(),
            Value::String(fingerprint),
        );
    }
    payload.insert(
        "providerInstanceId".into(),
        Value::String(instance.instance_id.clone()),
    );
    if let Some(selection) = model_selection.and_then(Value::as_object) {
        payload.insert("modelSelection".into(), Value::Object(selection.clone()));
    }

    conn.execute(
        "INSERT INTO provider_session_runtime \
         (thread_id, provider_name, adapter_key, runtime_mode, status, last_seen_at, \
          resume_cursor_json, provider_instance_id, runtime_payload_json) \
         VALUES (?1, 'claudeAgent', ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
         ON CONFLICT(thread_id) DO UPDATE SET \
          provider_name = excluded.provider_name, \
          adapter_key = excluded.adapter_key, \
          runtime_mode = excluded.runtime_mode, \
          status = excluded.status, \
          last_seen_at = excluded.last_seen_at, \
          resume_cursor_json = excluded.resume_cursor_json, \
          provider_instance_id = excluded.provider_instance_id, \
          runtime_payload_json = excluded.runtime_payload_json",
        params![
            thread_id,
            adapter_key,
            runtime_mode,
            status,
            now,
            resume_cursor_json,
            instance.instance_id,
            Value::Object(payload).to_string(),
        ],
    )
    .map_err(|error| err(format!("persist Claude launch binding: {error}")))?;

    Ok(ClaudeRuntimeBinding::Authoritative(resume_session_id))
}

/// Record the native session id the Claude CLI reports for the live process.
/// Only the opaque cursor changes; the authoritative launch payload stays
/// untouched so restart compatibility still compares the original binding.
pub(crate) fn record_claude_session_cursor(
    conn: &Connection,
    thread_id: &str,
    session_id: &str,
    now: &str,
) -> Result<(), WsErr> {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return Ok(());
    }
    let cursor_json = json!({ "resume": session_id }).to_string();
    let provider_name: Option<String> = conn
        .query_row(
            "SELECT provider_name FROM provider_session_runtime WHERE thread_id = ?1",
            params![thread_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| err(format!("read Claude runtime binding: {error}")))?;
    match provider_name.as_deref() {
        Some("claudeAgent") => {
            conn.execute(
                "UPDATE provider_session_runtime \
                 SET resume_cursor_json = ?2, last_seen_at = ?3 WHERE thread_id = ?1",
                params![thread_id, cursor_json, now],
            )
            .map_err(|error| err(format!("persist Claude resume cursor: {error}")))?;
        }
        Some(_) => {}
        None => {
            conn.execute(
                "INSERT INTO provider_session_runtime \
                 (thread_id, provider_name, adapter_key, status, last_seen_at, resume_cursor_json) \
                 VALUES (?1, 'claudeAgent', 'claudeAgent', 'stopped', ?2, ?3)",
                params![thread_id, now, cursor_json],
            )
            .map_err(|error| err(format!("persist Claude resume cursor: {error}")))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod claude_runtime_binding_tests;
