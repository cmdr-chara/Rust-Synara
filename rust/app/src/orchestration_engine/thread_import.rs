use super::{
    Value, WsErr, err, json, messages_import, open_state_rw, params, sanitize_provider_options,
    uuid_v4,
};

fn import_paths_equal(left: &str, right: &str) -> bool {
    let canonical = |value: &str| {
        std::fs::canonicalize(value)
            .unwrap_or_else(|_| std::path::PathBuf::from(value))
            .to_string_lossy()
            .trim_end_matches('/')
            .to_string()
    };
    canonical(left) == canonical(right)
}

fn import_path_inside(root: &str, child: &str) -> bool {
    let root = std::path::Path::new(root);
    let child = std::path::Path::new(child);
    child.starts_with(root) && child != root
}

fn import_managed_worktree_path(external_cwd: &str, project_root: &str) -> Option<String> {
    let mut current = std::path::PathBuf::from(external_cwd);
    loop {
        let git_pointer = current.join(".git");
        if git_pointer.is_file() {
            if let Ok(contents) = std::fs::read_to_string(&git_pointer) {
                if let Some(root) = crate::project_imports::parse_worktree_root(
                    &contents,
                    &current.to_string_lossy(),
                ) {
                    if import_paths_equal(&root, project_root) {
                        return Some(current.to_string_lossy().to_string());
                    }
                }
            }
        }
        if !current.pop() {
            return None;
        }
    }
}

fn import_iso_to_ms(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.timestamp_millis())
}

fn import_iso_from_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|date| date.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_string())
}

/// Upstream finalizeImportedMessages: every projected imported row receives a
/// distinct monotonically increasing timestamp. Missing, invalid, equal, or
/// regressing provider timestamps are repaired one millisecond after the
/// previous row; valid increasing timestamps keep their source time.
fn finalize_imported_timestamps(
    imported: Vec<(String, String, Option<String>, String)>,
) -> Vec<(String, String, Option<String>, String)> {
    let first_dated = imported.iter().enumerate().find_map(|(index, row)| {
        row.2
            .as_deref()
            .and_then(import_iso_to_ms)
            .map(|ms| (index, ms))
    });
    let mut previous_ms = first_dated
        .map(|(index, first_ms)| first_ms - index as i64 - 1)
        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis() - 1);
    imported
        .into_iter()
        .map(|(role, text, timestamp, source_id)| {
            let candidate = timestamp
                .as_deref()
                .and_then(import_iso_to_ms)
                .unwrap_or(previous_ms + 1);
            let created_ms = candidate.max(previous_ms + 1);
            previous_ms = created_ms;
            (role, text, Some(import_iso_from_ms(created_ms)), source_id)
        })
        .collect()
}

/// Lean port of upstream importThreadRoute for claude+codex: validates the
/// thread, reads the provider-native transcript straight from disk (the same
/// files the discovery catalog scans), projects messages with
/// `import:{thread}:{provider}:{sourceId}` ids, and binds the external resume
/// cursor so the next turn continues that session. OMP and Droid file-backed
/// sessions are imported through the same local history readers as the
/// upstream adapters. OpenCode sessions are read through configured external
/// server URLs or a short-lived managed server.
fn import_provider_binary_available(
    instance: &crate::provider_instances::ResolvedInstance,
) -> bool {
    let configured = instance
        .config
        .get("binaryPath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let default = match instance.driver.as_str() {
        "claudeAgent" | "claude" => "claude",
        "devinCloud" => "devin",
        other => other,
    };
    if instance.driver == "devinCloud"
        && configured.map(|binary| binary == "devin").unwrap_or(true)
        && let Some(binary) = crate::acp_runner::resolve_provider_cli("devinCloud")
        && (binary.contains('/') || binary.contains('\\'))
        && std::path::Path::new(&binary).is_file()
    {
        return true;
    }
    crate::process_command::executable_on_path(configured.unwrap_or(default))
}

pub(super) fn import_thread(payload: &Value) -> Result<Value, WsErr> {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .ok_or_else(|| err("threadId is required"))?;
    let external_id = payload
        .get("externalId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err("externalId is required"))?;
    let conn = open_state_rw()?;
    let thread: Option<(String, String)> = conn
        .query_row(
            "SELECT model_selection_json, project_id FROM projection_threads WHERE thread_id = ?1 AND deleted_at IS NULL",
            params![thread_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    let Some((model_selection, project_id)) = thread else {
        return Err(err(format!("Thread '{thread_id}' was not found.")));
    };
    // Upstream refuses to import into a thread with a live provider session.
    let active: bool = conn
        .query_row(
            "SELECT COUNT(1) FROM projection_thread_sessions WHERE thread_id = ?1 AND status != 'stopped'",
            params![thread_id],
            |r| r.get::<_, i64>(0),
        )
        .map(|n| n > 0)
        .unwrap_or(false);
    if active {
        return Err(err(format!(
            "Thread '{thread_id}' already has an active provider session."
        )));
    }
    let model_selection_value =
        serde_json::from_str::<Value>(&model_selection).unwrap_or(json!({}));
    let provider = model_selection_value
        .get("provider")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| "claudeAgent".to_string());
    let instance_id = model_selection_value
        .get("instanceId")
        .and_then(Value::as_str)
        .map(str::to_string);
    // Import uses the selected provider account boundary, not merely the
    // transcript format. Match upstream resolveImportedThreadProviderOptions:
    // unknown ids and disabled accounts fail before any provider state changes.
    let settings = crate::server_settings::current();
    let selected_instance = crate::provider_instances::resolve_instance(
        &settings,
        instance_id.as_deref(),
        Some(provider.as_str()),
    );
    let Some(selected_instance) = selected_instance else {
        let id = instance_id.as_deref().unwrap_or(provider.as_str());
        return Err(err(format!(
            "Unknown provider instance '{id}' for thread import."
        )));
    };
    if selected_instance.driver != provider {
        let id = instance_id.as_deref().unwrap_or(provider.as_str());
        return Err(err(format!(
            "Unknown provider instance '{id}' for thread import."
        )));
    }
    if !selected_instance.enabled {
        return Err(err(format!(
            "Provider instance '{}' is disabled for thread import.",
            selected_instance.instance_id
        )));
    }
    if !import_provider_binary_available(&selected_instance) {
        return Err(err(format!(
            "Provider instance '{}' cannot start because its CLI is unavailable.",
            selected_instance.instance_id
        )));
    }

    // Locate the provider-native transcript by external id. OpenCode sessions
    // are workspace-scoped, so resolve the same cwd the runners use before
    // launching its short-lived managed server.
    let home = std::env::var("HOME").unwrap_or_default();
    let thread_cwd: Option<String> = conn
        .query_row(
            "SELECT COALESCE(NULLIF(working_directory, ''), NULLIF(worktree_path, ''), NULLIF(associated_worktree_path, ''), (SELECT workspace_root FROM projection_projects WHERE project_id=projection_threads.project_id)) FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    let project_workspace_root: Option<String> = conn
        .query_row(
            "SELECT workspace_root FROM projection_projects WHERE project_id = ?1",
            params![project_id],
            |row| row.get(0),
        )
        .ok();
    let omp_history = if provider == "omp" {
        let agent_dir = crate::omp_import::resolve_omp_agent_dir(instance_id.as_deref());
        Some(
            crate::omp_import::read_omp_session_history(&agent_dir, external_id).ok_or_else(
                || {
                    err(format!(
                        "Oh My Pi session '{external_id}' was not found locally."
                    ))
                },
            )?,
        )
    } else {
        None
    };
    let factory_history = if provider == "droid" {
        Some(
            crate::factory_import::read_factory_session_history(
                std::path::Path::new(&home),
                external_id,
            )
            .ok_or_else(|| {
                err(format!(
                    "Droid session '{external_id}' was not found locally."
                ))
            })?,
        )
    } else {
        None
    };
    let opencode_history = if provider == "opencode" {
        Some(crate::opencode_runner::read_external_history(
            thread_cwd.as_deref().unwrap_or(""),
            external_id,
            instance_id.as_deref(),
        )?)
    } else {
        None
    };
    let cloud_history = if provider == "devinCloud" {
        Some(crate::acp_runner::read_devin_cloud_transcript(external_id)?)
    } else {
        None
    };
    let transcript_path: Option<std::path::PathBuf> = if provider == "omp"
        || provider == "droid"
        || provider == "opencode"
        || provider == "devinCloud"
    {
        None
    } else {
        match provider.as_str() {
            "claudeAgent" | "claude" => {
                let target = format!("{external_id}.jsonl");
                let mut found = None;
                for config_dir in
                    crate::project_imports::claude_config_dirs_for_import(instance_id.as_deref())
                {
                    let projects = std::path::PathBuf::from(config_dir).join("projects");
                    if let Ok(dirs) = std::fs::read_dir(&projects) {
                        for dir in dirs.flatten() {
                            let candidate = dir.path().join(&target);
                            if candidate.is_file() {
                                found = Some(candidate);
                                break;
                            }
                        }
                    }
                    if found.is_some() {
                        break;
                    }
                }
                found
            }
            "codex" => {
                // Codex rollout files embed the session id in the file name.
                // Imports must look in the same account boundary that created
                // the session: ambient/default homes plus configured instance
                // homes and explicit CODEX_HOME environments.
                let mut homes = vec![std::path::PathBuf::from(&home).join(".codex")];
                if let Ok(value) = std::env::var("CODEX_HOME") {
                    if !value.trim().is_empty() {
                        homes.push(std::path::PathBuf::from(value));
                    }
                }
                if let Ok(value) = std::env::var("SYNARA_HOME") {
                    homes.push(std::path::PathBuf::from(value).join("codex-home-overlay"));
                }
                let settings = crate::server_settings::current();
                if let Some(instance) = crate::provider_instances::resolve_instance(
                    &settings,
                    instance_id.as_deref(),
                    Some("codex"),
                ) {
                    if let Some(value) = crate::provider_instances::instance_home_path(&instance) {
                        homes.push(std::path::PathBuf::from(value));
                    }
                    for (key, value) in
                        crate::provider_instances::instance_start_environment(&instance)
                    {
                        if key == "CODEX_HOME" && !value.trim().is_empty() {
                            homes.push(std::path::PathBuf::from(value));
                        }
                    }
                }
                homes.dedup();
                let mut found = None;
                fn scan(
                    dir: &std::path::Path,
                    needle: &str,
                    depth: u32,
                ) -> Option<std::path::PathBuf> {
                    if depth == 0 {
                        return None;
                    }
                    for entry in std::fs::read_dir(dir).ok()?.flatten() {
                        let path = entry.path();
                        if path.is_dir() {
                            if let Some(hit) = scan(&path, needle, depth - 1) {
                                return Some(hit);
                            }
                        } else if entry.file_name().to_string_lossy().contains(needle) {
                            return Some(path);
                        }
                    }
                    None
                }
                for home in homes {
                    let sessions = home.join("sessions");
                    if sessions.is_dir() {
                        found = scan(&sessions, external_id, 4);
                        if found.is_some() {
                            break;
                        }
                    }
                }
                found
            }
            other => {
                return Err(err(format!(
                    "Session import is not available for provider '{other}' in the native server."
                )));
            }
        }
    };

    let mut omp_last_model: Option<String> = None;
    let mut omp_thinking_level: Option<String> = None;
    let mut external_cwd: Option<String> = omp_history
        .as_ref()
        .and_then(|history| history.cwd.clone())
        .or_else(|| {
            factory_history
                .as_ref()
                .and_then(|history| history.cwd.clone())
        })
        .or_else(|| {
            opencode_history
                .as_ref()
                .and_then(|history| history.cwd.clone())
        });
    // Map transcript lines to (role, text, timestamp, source id) tuples.
    let mut claude_session_cwd: Option<String> = None;
    let mut imported: Vec<(String, String, Option<String>, String)> = Vec::new();
    if let Some(history) = cloud_history.as_ref() {
        imported.extend(history.iter().cloned());
    } else if let Some(history) = omp_history.as_ref() {
        omp_last_model = history.last_model.clone();
        omp_thinking_level = history.last_thinking_level.clone();
        for (index, message) in history.messages.iter().enumerate() {
            imported.push((
                message.role.clone(),
                message.text.clone(),
                message.timestamp.clone(),
                format!("{index}:0:{}", message.id),
            ));
        }
    } else if let Some(history) = factory_history.as_ref() {
        for (index, message) in history.messages.iter().enumerate() {
            imported.push((
                message.role.clone(),
                message.text.clone(),
                message.timestamp.clone(),
                format!("{index}:0:{}", message.id),
            ));
        }
    } else if let Some(history) = opencode_history.as_ref() {
        for (index, message) in history.messages.iter().enumerate() {
            imported.push((
                message.role.clone(),
                message.text.clone(),
                None,
                format!("{index}:0:{}", message.id),
            ));
        }
    } else {
        let Some(path) = transcript_path else {
            return Err(err(format!(
                "Session '{external_id}' was not found on this machine."
            )));
        };
        let content = std::fs::read(&path)
            .map_err(|e| err(format!("Failed to read session history: {e}")))?;
        for (index, line) in content.split(|b| *b == b'\n').enumerate() {
            if line.len() < 4 || line.len() > 8 * 1024 * 1024 {
                continue;
            }
            let Ok(entry) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            let timestamp = entry
                .get("timestamp")
                .and_then(Value::as_str)
                .map(str::to_string);
            if provider == "codex" {
                // Rollout lines wrap payload items; user/assistant messages carry
                // content parts with text.
                if entry.get("type").and_then(Value::as_str) == Some("session_meta")
                    && external_cwd.is_none()
                {
                    external_cwd = entry
                        .get("payload")
                        .and_then(|payload| payload.get("cwd"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
                let item = entry.get("payload").cloned().unwrap_or(entry.clone());
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                if item_type != "user_message"
                    && item_type != "assistant_message"
                    && item_type != "message"
                {
                    continue;
                }
                let role = item
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or(if item_type == "user_message" {
                        "user"
                    } else {
                        "assistant"
                    })
                    .to_string();
                if role != "user" && role != "assistant" {
                    continue;
                }
                let text_out = item
                    .get("content")
                    .and_then(Value::as_array)
                    .map(|parts| {
                        parts
                            .iter()
                            .filter_map(|p| p.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("")
                    })
                    .or_else(|| item.get("text").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_default();
                if text_out.trim().is_empty() {
                    continue;
                }
                let source_id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| index.to_string());
                imported.push((role, text_out, timestamp, source_id));
            } else {
                if claude_session_cwd.is_none()
                    && let Some(cwd) = entry
                        .get("cwd")
                        .and_then(Value::as_str)
                        .filter(|cwd| !cwd.trim().is_empty())
                {
                    claude_session_cwd = Some(cwd.to_string());
                }
                let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
                if entry_type != "user" && entry_type != "assistant" {
                    continue;
                }
                if entry.get("isSidechain").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                let message = entry.get("message").cloned().unwrap_or(json!({}));
                let text_out = message
                    .get("content")
                    .and_then(Value::as_array)
                    .map(|parts| {
                        parts
                            .iter()
                            .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
                            .filter_map(|p| p.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .or_else(|| {
                        message
                            .get("content")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_default();
                if text_out.trim().is_empty() {
                    continue;
                }
                let source_id = entry
                    .get("uuid")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| index.to_string());
                imported.push((entry_type.to_string(), text_out, timestamp, source_id));
            }
        }
    }
    if matches!(provider.as_str(), "claudeAgent" | "claude")
        && let (Some(expected), Some(actual)) =
            (thread_cwd.as_deref(), claude_session_cwd.as_deref())
        && !import_paths_equal(expected, actual)
    {
        return Err(err(format!(
            "Claude session '{external_id}' exists, but not for this workspace. Claude resume only works when the session file is stored for '{expected}'."
        )));
    }
    imported = finalize_imported_timestamps(imported);
    if imported.is_empty() {
        return Err(err("The session transcript has no importable messages."));
    }

    let now = crate::projects_fileops::iso8601(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    );

    // Provider-native sessions remember the workspace they were created in.
    // Match upstream imported provider context: a session from the project
    // root resets the thread to local mode, while one inside a managed
    // worktree of that project binds the thread to that worktree. Nested
    // project directories and unrelated paths do not rewrite thread metadata.
    if let (Some(project_root), Some(external_cwd)) =
        (project_workspace_root.as_deref(), external_cwd.as_deref())
    {
        if import_paths_equal(project_root, external_cwd) {
            let _ = conn.execute(
                "UPDATE projection_threads SET env_mode = 'local', worktree_path = NULL, associated_worktree_path = NULL, associated_worktree_branch = NULL, associated_worktree_ref = NULL, updated_at = ?2 WHERE thread_id = ?1",
                params![thread_id, now],
            );
        } else if !import_path_inside(project_root, external_cwd) {
            if let Some(worktree_path) = import_managed_worktree_path(external_cwd, project_root) {
                let _ = conn.execute(
                    "UPDATE projection_threads SET env_mode = 'worktree', branch = NULL, worktree_path = ?2, associated_worktree_path = ?2, associated_worktree_branch = NULL, associated_worktree_ref = NULL, updated_at = ?3 WHERE thread_id = ?1",
                    params![thread_id, worktree_path, now],
                );
            }
        }
    }

    // Project messages with upstream-exact id derivation, then bind the
    // resume cursor so the next turn continues the external session.
    let provider_key = match provider.as_str() {
        "codex" => "codex",
        "omp" => "omp",
        "droid" => "droid",
        "opencode" => "opencode",
        "devinCloud" => "devinCloud",
        _ => "claudeAgent",
    };
    let imported_messages: Vec<Value> = imported
        .iter()
        .map(|(role, text_out, timestamp, source_id)| {
            json!({
                "messageId": format!("import:{thread_id}:{provider_key}:{source_id}"),
                "role": role,
                "text": text_out,
                "createdAt": timestamp.clone().unwrap_or_else(|| now.clone()),
                "updatedAt": timestamp.clone().unwrap_or_else(|| now.clone()),
                "source": "imported",
            })
        })
        .collect();
    let import_command = json!({
        "type": "thread.messages.import",
        "commandId": uuid_v4(),
        "threadId": thread_id,
        "createdAt": now,
        "messages": imported_messages,
    });
    messages_import(import_command.as_object().unwrap())?;
    let mut effective_model_selection = model_selection_value.clone();
    if provider == "omp" {
        if let Some(model) = omp_last_model.as_deref() {
            let mut effective = effective_model_selection.clone();
            effective["provider"] = json!("omp");
            effective["model"] = json!(model);
            const OMP_THINKING_LEVELS: &[&str] = &[
                "off", "auto", "minimal", "low", "medium", "high", "xhigh", "max",
            ];
            if let Some(level) = omp_thinking_level
                .as_deref()
                .filter(|level| OMP_THINKING_LEVELS.contains(level))
            {
                if !effective.get("options").is_some_and(Value::is_object) {
                    effective["options"] = json!({});
                }
                effective["options"]["thinkingLevel"] = json!(level);
            }
            let _ = conn.execute(
                "UPDATE projection_threads SET model_selection_json = ?2 WHERE thread_id = ?1",
                params![thread_id, effective.to_string()],
            );
            effective_model_selection = effective;
        }
    }
    let cursor = match provider_key {
        "codex" => json!({ "threadId": external_id }),
        "omp" | "droid" => json!({ "schemaVersion": 1, "sessionId": external_id }),
        "opencode" => json!({ "openCodeSessionId": external_id }),
        "devinCloud" => json!({ "sessionId": external_id }),
        _ => json!({ "resume": external_id }),
    };
    let now2 = now.clone();
    let mut runtime_payload = json!({
        "providerInstanceId": selected_instance.instance_id,
        "modelSelection": effective_model_selection,
        "importedAt": now,
    });
    if provider == "codex" {
        let base_env: Vec<(String, String)> = std::env::vars().collect();
        let home_dir = crate::server_lifecycle::canonical_workspace_roots()
            .0
            .to_string_lossy()
            .into_owned();
        let identity = crate::usage_limit_binding::codex_continuation_identity_for_instance(
            crate::usage_limit_binding::current_platform(),
            &base_env,
            &home_dir,
            &selected_instance,
        );
        runtime_payload["continuationIdentity"] =
            identity.map(Value::String).unwrap_or(Value::Null);
    }
    if provider_key == "claudeAgent" {
        let base_env: Vec<(String, String)> = std::env::vars().collect();
        let home_dir = crate::server_lifecycle::canonical_workspace_roots()
            .0
            .to_string_lossy()
            .into_owned();
        let identity = crate::usage_limit_binding::claude_continuation_identity_for_instance(
            crate::usage_limit_binding::current_platform(),
            &base_env,
            &home_dir,
            &selected_instance,
        );
        runtime_payload["continuationIdentity"] =
            identity.map(Value::String).unwrap_or(Value::Null);
        let options = crate::usage_limit_binding::claude_provider_start_options(&selected_instance);
        let fingerprint = crate::usage_limit_binding::credentials_fingerprint_for_provider(
            "claudeAgent",
            options.as_ref(),
        );
        runtime_payload["providerOptions"] = options
            .as_ref()
            .map(sanitize_provider_options)
            .unwrap_or(Value::Null);
        runtime_payload["providerOptionsCredentialsFingerprint"] =
            fingerprint.map(Value::String).unwrap_or(Value::Null);
    }
    conn.execute(
        "INSERT INTO provider_session_runtime (thread_id, provider_name, adapter_key, status, last_seen_at, resume_cursor_json, provider_instance_id, runtime_payload_json) VALUES (?1, ?2, ?2, 'stopped', ?3, ?4, ?5, ?6) ON CONFLICT(thread_id) DO UPDATE SET provider_name = excluded.provider_name, adapter_key = excluded.adapter_key, resume_cursor_json = excluded.resume_cursor_json, last_seen_at = excluded.last_seen_at, provider_instance_id = excluded.provider_instance_id, runtime_payload_json = excluded.runtime_payload_json",
        params![
            thread_id,
            provider_key,
            now2,
            cursor.to_string(),
            selected_instance.instance_id,
            runtime_payload.to_string(),
        ],
    )
    .map_err(|e| err(format!("resume cursor binding: {e}")))?;
    conn.execute(
        "INSERT OR REPLACE INTO projection_thread_sessions (thread_id, status, provider_name, provider_session_id, provider_thread_id, active_turn_id, last_error, updated_at, runtime_mode, provider_instance_id) VALUES (?1, 'stopped', ?2, ?5, NULL, NULL, NULL, ?3, COALESCE((SELECT runtime_mode FROM projection_thread_sessions WHERE thread_id = ?1), 'full-access'), ?4)",
        params![thread_id, provider_key, now, selected_instance.instance_id, external_id],
    )
    .map_err(|e| err(format!("imported session binding: {e}")))?;
    Ok(json!({ "threadId": thread_id }))
}

#[cfg(test)]
mod import_finalization_tests;
