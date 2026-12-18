//! Tool-free, ephemeral Codex sessions for structured text generation.
use super::*;
use std::time::Duration;

fn isolated_codex_command(
    instance: Option<&str>,
    home: &std::path::Path,
) -> Result<std::process::Command, WsErr> {
    let work = home.join("work");
    let mut command = crate::codex_runner::codex_process_command(instance, Some(&work))?;
    // Use the selected provider's sanitized environment for network settings.
    // The helper must not inherit user config, shell startup or plugin paths.
    let allowed = command
        .get_envs()
        .filter_map(|(key, value)| {
            let name = key.to_str()?.to_ascii_uppercase();
            let keep = name.starts_with("LC_")
                || matches!(
                    name.as_str(),
                    "LANG"
                        | "LANGUAGE"
                        | "TZ"
                        | "HTTP_PROXY"
                        | "HTTPS_PROXY"
                        | "ALL_PROXY"
                        | "NO_PROXY"
                        | "SSL_CERT_FILE"
                        | "SSL_CERT_DIR"
                        | "NODE_EXTRA_CA_CERTS"
                        | "CURL_CA_BUNDLE"
                        | "REQUESTS_CA_BUNDLE"
                        | "OPENAI_API_KEY"
                        | "CODEX_API_KEY"
                        | "OPENAI_BASE_URL"
                        | "OPENAI_ORGANIZATION"
                        | "OPENAI_ORG_ID"
                        | "OPENAI_PROJECT"
                );
            keep.then_some((key.to_owned(), value?.to_owned()))
        })
        .collect::<Vec<_>>();
    command.env_clear().envs(allowed);
    for name in ["PATH", "SystemRoot", "WINDIR", "COMSPEC", "PATHEXT"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    for name in ["HOME", "USERPROFILE", "CODEX_HOME", "CODEX_SQLITE_HOME"] {
        command.env(name, home);
    }
    for name in ["TMPDIR", "TMP", "TEMP"] {
        command.env(name, home.join("tmp"));
    }
    for kind in ["CONFIG", "CACHE", "DATA", "STATE"] {
        command.env(
            format!("XDG_{kind}_HOME"),
            home.join(format!("xdg-{}", kind.to_lowercase())),
        );
    }
    command.current_dir(&work).env("PWD", work);
    Ok(command)
}

pub(super) fn generate(
    model: &Value,
    prompt: &str,
    schema: &Value,
    timeout: Duration,
    cancel: Option<CliCancellationToken>,
) -> Result<Value, WsErr> {
    // External policy layers can inject tools even into a fresh Codex home.
    if ["config.toml", "managed_config.toml", "requirements.toml"]
        .iter()
        .any(|name| {
            std::path::Path::new("/etc/codex")
                .join(name)
                .try_exists()
                .unwrap_or(true)
        })
    {
        return Err(err("External Codex configuration"));
    }
    #[cfg(target_os = "macos")]
    for key in ["config_toml_base64", "requirements_toml_base64"] {
        use std::process::{Command, Stdio};
        let mut command = Command::new("/usr/bin/defaults");
        command
            .args(["read", "com.openai.codex", key])
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let missing = crate::process_command::run_command_with_timeout(
            command,
            Duration::from_secs(1),
        )
        .ok()
        .flatten()
        .is_some_and(|out| {
            out.code != 0
                && (out.stderr.contains("does not exist")
                    || out.stderr.trim()
                        == format!(
                            "Error: Could not find key '{key}' in domain 'com.openai.codex'."
                        ))
        });
        if !missing {
            return Err(err("Managed Codex configuration"));
        }
    }
    let directory = textgen_temp_dir()?;
    let result = (|| {
        let slug = model["model"]
            .as_str()
            .filter(|s| {
                !s.trim().is_empty() && !s.starts_with('-') && !s.contains(char::is_control)
            })
            .ok_or_else(|| err("Missing Codex model"))?;
        let option = model_selection_string_option(model, "reasoningEffort");
        let effort = option
            .as_deref()
            .map(str::trim)
            .filter(|level| {
                level.len() <= 32
                    && level.starts_with(|c: char| c.is_ascii_alphabetic())
                    && level
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            })
            .unwrap_or("low");
        let catalog = json!({"models":[{
            "slug":slug, "display_name":slug, "description":"Synara text generation",
            "default_reasoning_level":effort,"supported_reasoning_levels":[{"effort":effort,"description":effort}],
            "shell_type":"shell_command","visibility":"hide","minimal_client_version":"0.105.0",
            "supported_in_api":true,"priority":0,"upgrade":null,
            "base_instructions":"Return structured text only. No tools are available.",
            "supports_reasoning_summaries":false,"support_verbosity":false,"default_verbosity":null,
            "apply_patch_tool_type":null,"truncation_policy":{"mode":"bytes","limit":10000},
            "supports_parallel_tool_calls":false,"context_window":272000,"experimental_supported_tools":[],
            "input_modalities":["text"],"prefer_websockets":false
        }]});
        let work = directory.join("work");
        let schema_path = directory.join("schema.json");
        let models = directory.join("models.json");
        let output = directory.join("answer.json");
        std::fs::create_dir(&work)
            .and_then(|_| std::fs::create_dir(directory.join("tmp")))
            .and_then(|_| std::fs::write(&schema_path, schema.to_string()))
            .and_then(|_| std::fs::write(&models, catalog.to_string()))
            .map_err(|e| err(&e.to_string()))?;
        let instance = model["instanceId"].as_str();
        let mut probe = isolated_codex_command(instance, &directory)?;
        probe.arg("--version");
        let probe_result = run_generation(probe, "", Duration::from_secs(2), cancel.clone())?;
        let version = crate::provider_cache::parse_codex_cli_version(&probe_result.stdout)
            .filter(|v| {
                probe_result.code == 0
                    && !probe_result.timed_out
                    && !crate::provider_cache::compare_codex_versions(v, "0.105.0").is_lt()
            })
            .ok_or_else(|| err("Incompatible Codex version"))?;
        let mut command = isolated_codex_command(instance, &directory)?;
        command
            .args([
                "exec",
                "--ephemeral",
                "--skip-git-repo-check",
                "-s",
                "read-only",
                "--model",
                slug,
            ])
            .args([
                "-c",
                "approval_policy=\"never\"",
                "-c",
                "web_search=\"disabled\"",
                "-c",
                &format!("model_reasoning_effort={}", json!(effort)),
                "-c",
                "include_apply_patch_tool=false",
                "-c",
                "experimental_use_freeform_apply_patch=false",
                "-c",
                "experimental_use_unified_exec_tool=false",
                "-c",
                "tools.web_search=false",
                "-c",
                "tools.experimental_request_user_input.enabled=false",
                "-c",
                "tools.update_plan.enabled=false",
                "-c",
                "cloud.skills.enabled=false",
                "-c",
                "tools.view_image=false",
                "-c",
                "skills.include_instructions=false",
            ])
            .arg("-c")
            .arg(format!("model_catalog_json={}", json!(models)));
        // Older clients interpret each entry in [agents] as a named role.
        if !crate::provider_cache::compare_codex_versions(&version, "0.145.0").is_lt() {
            command.args(["-c", "agents.enabled=false"]);
        }
        for feature in [
            "shell_tool",
            "unified_exec",
            "apply_patch_freeform",
            "js_repl",
            "js_repl_tools_only",
            "code_mode",
            "multi_agent",
            "collab",
            "apps",
            "connectors",
            "apps_mcp_gateway",
            "plugins",
            "skill_mcp_dependency_install",
            "search_tool",
            "tool_search",
            "web_search",
            "web_search_request",
            "web_search_cached",
            "image_generation",
            "imagegen",
            "artifact",
            "artifact_tool",
            "memories",
            "memory_tool",
            "dynamic_tools",
            "view_image",
            "goals",
            "hooks",
            "shell_snapshot",
            "multi_agent_v2",
            "enable_fanout",
            "request_permissions_tool",
            "standalone_web_search",
            "tool_suggest",
            "code_mode_only",
            "deferred_executor",
            "context_management",
            "current_time_reminder",
            "token_budget",
        ] {
            command.arg("-c").arg(format!("features.{feature}=false"));
        }
        command
            .arg("--output-schema")
            .arg(schema_path)
            .arg("--output-last-message")
            .arg(&output)
            .arg("-");
        let capture = run_generation(command, prompt, timeout, cancel)?;
        if capture.timed_out
            || capture.code != 0
            || std::fs::metadata(&output).map_or(true, |f| f.len() > 65536)
        {
            return Err(err("Codex generation unavailable"));
        }
        std::fs::read(output)
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .ok_or_else(|| err("Invalid Codex structured output"))
    })();
    let _ = std::fs::remove_dir_all(directory);
    result
}
