//! Provider account authentication launches for terminal sign-in windows.
//!
//! Port of upstream `terminal/providerAuthentication.ts`: resolve the exact
//! command, arguments, environment, and cwd for one provider account's
//! sign-in entry point. The server — never the renderer — selects the entry
//! point, so a terminal open carrying `providerAuthInstanceId` can only run
//! the upstream-defined login command for that account.

use serde_json::{json, Value};

use crate::provider_instances::{instance_start_environment, resolve_instance};

pub(crate) struct ProviderAuthLaunch {
    pub instance_id: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: String,
}

fn cli_command_for_driver(driver: &str) -> Option<&'static str> {
    Some(match driver {
        "codex" => "codex",
        "claudeAgent" => "claude",
        "cursor" => "cursor-agent",
        "devin" => "devin",
        "antigravity" => "agy",
        "grok" => "grok",
        "droid" => "droid",
        "opencode" => "opencode",
        "pi" => "pi",
        "omp" => "omp",
        _ => return None,
    })
}

/// Upstream `PROVIDER_AUTHENTICATION[driver].args`.
fn auth_args_for_driver(driver: &str) -> Option<&'static [&'static str]> {
    Some(match driver {
        "codex" => &["login"],
        "claudeAgent" => &["auth", "login"],
        "cursor" => &["login"],
        "devin" => &["auth", "login"],
        "antigravity" => &[],
        "grok" => &["login"],
        "droid" => &[],
        "opencode" => &["auth", "login"],
        "pi" => &[],
        "omp" => &[],
        _ => return None,
    })
}

fn trim_config(config: &Value, key: &str) -> Option<String> {
    config
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn canonical_env_key(key: &str) -> String {
    if cfg!(windows) {
        key.to_uppercase()
    } else {
        key.to_string()
    }
}

fn upsert_env(environment: &mut Vec<(String, String)>, key: &str, value: String) {
    let key = canonical_env_key(key);
    if let Some((name, existing)) = environment
        .iter_mut()
        .find(|(name, _)| canonical_env_key(name) == key)
    {
        *name = key;
        *existing = value;
    } else {
        environment.push((key, value));
    }
}

/// Home mirroring consistent with the provider health probes: credentials
/// written by a sign-in window must land exactly where probes and sessions
/// read them. Mirrors XDG and Windows profile variables from the home root.
fn auth_home_environment(home_path: &str) -> Vec<(String, String)> {
    let home = std::path::PathBuf::from(home_path);
    let mut env = vec![
        ("HOME".to_string(), home_path.to_string()),
        (
            "XDG_CACHE_HOME".to_string(),
            home.join(".cache").to_string_lossy().to_string(),
        ),
        (
            "XDG_CONFIG_HOME".to_string(),
            home.join(".config").to_string_lossy().to_string(),
        ),
        (
            "XDG_DATA_HOME".to_string(),
            home.join(".local").join("share").to_string_lossy().to_string(),
        ),
        (
            "XDG_STATE_HOME".to_string(),
            home.join(".local").join("state").to_string_lossy().to_string(),
        ),
    ];
    if cfg!(windows) {
        env.push(("USERPROFILE".to_string(), home_path.to_string()));
        let appdata = home.join("AppData");
        env.push((
            "APPDATA".to_string(),
            appdata.join("Roaming").to_string_lossy().to_string(),
        ));
        env.push((
            "LOCALAPPDATA".to_string(),
            appdata.join("Local").to_string_lossy().to_string(),
        ));
        let chars: Vec<char> = home_path.chars().collect();
        if chars.len() >= 3
            && chars[0].is_ascii_alphabetic()
            && chars[1] == ':'
            && matches!(chars[2], '\\' | '/')
        {
            env.push(("HOMEDRIVE".to_string(), chars[..2].iter().collect()));
            env.push(("HOMEPATH".to_string(), chars[2..].iter().collect()));
        }
    }
    env
}

fn hex_instance_id(instance_id: &str) -> String {
    instance_id.bytes().map(|b| format!("{b:02x}")).collect()
}

fn expand_home_path(value: &str, home_dir: &str) -> String {
    if value == "~" {
        return home_dir.to_string();
    }
    if let Some(rest) = value.strip_prefix("~/").or_else(|| value.strip_prefix("~\\")) {
        return format!("{home_dir}/{rest}");
    }
    value.to_string()
}

fn ensure_private_directory(path: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(path).map_err(|e| format!("failed to create {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn normalize_env_name(name: &str) -> String {
    if cfg!(windows) {
        name.trim().to_uppercase()
    } else {
        name.trim().to_string()
    }
}

fn generated_instance_home(driver: &str, instance_id: &str) -> String {
    let kind = match driver {
        "antigravity" => "gemini",
        "droid" => "kilo",
        "devin" => "devin",
        other => other,
    };
    std::path::Path::new(&crate::todo::state_dir())
        .join("provider-homes")
        .join(kind)
        .join(format!("instance-{}", hex_instance_id(instance_id)))
        .to_string_lossy()
        .to_string()
}

/// Upstream `prepareProviderAuthenticationSettings`: devin/antigravity/droid
/// instances with a deliberate environment or profile root get their account
/// home variables saved into settings before login, so probes and later
/// sessions read the same credentials instead of a terminal-only synthetic
/// home. Returns the settings patch to apply, or `Ok(None)` when the account
/// needs no preparation.
pub(crate) fn prepare_provider_authentication_settings(
    settings: &Value,
    instance_id: &str,
) -> Result<Option<Value>, String> {
    let instance = resolve_instance(settings, Some(instance_id), None)
        .filter(|instance| instance.enabled)
        .ok_or_else(|| "This provider account is missing or disabled.".to_string())?;
    if instance.driver == "opencode" && trim_config(&instance.config, "serverUrl").is_some() {
        return Err(
            "This account uses an external OpenCode server. Authenticate on that server, then refresh status."
                .to_string(),
        );
    }
    let raw = settings
        .get("providerInstances")
        .and_then(Value::as_object)
        .and_then(|map| map.get(instance_id))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let raw_environment = raw.get("environment").and_then(Value::as_array);
    let profile_dir = trim_config(&instance.config, "profileDir").unwrap_or_default();
    if (instance.is_default && profile_dir.is_empty() && raw_environment.is_none())
        || !matches!(instance.driver.as_str(), "devin" | "antigravity" | "droid")
    {
        return Ok(None);
    }
    let selected: std::collections::HashMap<String, String> = instance
        .environment
        .iter()
        .map(|(key, value)| (normalize_env_name(key), value.clone()))
        .collect();
    let home = if !profile_dir.is_empty() {
        expand_home_path(&profile_dir, &dirs_home())
    } else if let Some(value) = selected
        .get(&normalize_env_name("HOME"))
        .or_else(|| selected.get(&normalize_env_name("USERPROFILE")))
    {
        value.clone()
    } else {
        generated_instance_home(&instance.driver, &instance.instance_id)
    };
    let mut defaults = auth_home_environment(&home);
    if instance.driver == "devin" && !cfg!(windows) {
        defaults.push(("windsurf_api_key".to_string(), String::new()));
    }
    let configured: std::collections::HashSet<String> = raw_environment
        .map(|vars| {
            vars.iter()
                .filter_map(|var| var.get("name").and_then(Value::as_str))
                .map(normalize_env_name)
                .collect()
        })
        .unwrap_or_default();
    let additions: Vec<Value> = defaults
        .into_iter()
        .filter(|(name, _)| !configured.contains(&normalize_env_name(name)))
        .map(|(name, value)| json!({"name": name, "value": value, "sensitive": false}))
        .collect();
    if additions.is_empty() {
        return Ok(None);
    }
    let mut environment = additions;
    if let Some(vars) = raw_environment {
        environment.extend(vars.iter().cloned());
    }
    Ok(Some(json!({
        "providerInstances": {
            instance_id: {
                "environment": environment,
            },
        },
    })))
}

/// Resolve the authentication launch for one provider account. Upstream
/// `resolveProviderAuthenticationLaunch`: the binary comes from the instance
/// `binaryPath` or the driver CLI lookup, the environment isolates provider
/// credentials and account homes, and the cwd is a private per-account root.
pub(crate) fn resolve_provider_authentication_launch(
    instance_id: &str,
) -> Result<ProviderAuthLaunch, String> {
    // Save the account home variables before login, upstream
    // `providerAuthResolver`: probes and later sessions must read the same
    // credentials the sign-in window writes.
    let current = crate::server_settings::current();
    let settings = match prepare_provider_authentication_settings(&current, instance_id)? {
        Some(patch) => crate::server_settings::update_settings(&patch).map_err(|error| error.0)?,
        None => current,
    };
    let instance = resolve_instance(&settings, Some(instance_id), None)
        .filter(|instance| instance.enabled)
        .ok_or_else(|| "This provider account is missing or disabled.".to_string())?;
    if instance.driver == "opencode" && trim_config(&instance.config, "serverUrl").is_some() {
        return Err(
            "This account uses an external OpenCode server. Authenticate on that server, then refresh status."
                .to_string(),
        );
    }
    let args = auth_args_for_driver(&instance.driver)
        .ok_or_else(|| "This provider account is missing or disabled.".to_string())?;
    let cli_command = cli_command_for_driver(&instance.driver)
        .ok_or_else(|| "This provider account is missing or disabled.".to_string())?;

    // Environment: the inherited process environment overlaid with the
    // deliberate instance configuration and the account home mirror, then
    // filtered down to the provider child boundary upstream
    // (`buildProviderChildEnvironment`): control-plane keys, native injection
    // hooks, and credentials outside the driver's grant set never cross.
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    for (key, value) in instance_start_environment(&instance) {
        upsert_env(&mut env, &key, value);
    }

    let home_dir = dirs_home();
    let state_dir = crate::todo::state_dir();
    let configured_home = crate::provider_instances::instance_home_path(&instance)
        .map(|value| expand_home_path(&value, &home_dir));
    // Only the deliberate instance environment is an account home boundary;
    // the ambient user HOME must not trigger mirroring that would clobber
    // inherited XDG variables.
    let env_home = instance
        .environment
        .iter()
        .find(|(key, _)| canonical_env_key(key) == canonical_env_key("HOME"))
        .map(|(_, value)| value.clone())
        .or_else(|| {
            instance
                .environment
                .iter()
                .find(|(key, _)| canonical_env_key(key) == canonical_env_key("USERPROFILE"))
                .map(|(_, value)| value.clone())
        });
    let generated_home = if configured_home.is_none() && env_home.is_none() && !instance.is_default
    {
        let generated = generated_instance_home(&instance.driver, &instance.instance_id);
        ensure_private_directory(std::path::Path::new(&generated))?;
        Some(generated)
    } else {
        None
    };
    if let Some(home) = configured_home.or(env_home).or(generated_home) {
        for (key, value) in auth_home_environment(&home) {
            upsert_env(&mut env, &key, value);
        }
    }
    let env = crate::provider_env::provider_child_environment(&instance.driver, &env);

    let cwd = std::path::Path::new(&state_dir)
        .join("provider-auth")
        .join(hex_instance_id(&instance.instance_id));
    ensure_private_directory(&cwd)?;

    let configured_binary = trim_config(&instance.config, "binaryPath");
    let binary = configured_binary.as_deref().unwrap_or(cli_command);
    let target = if binary.contains('/') || binary.contains('\\') {
        let path = std::path::PathBuf::from(binary);
        path.is_file().then(|| path.to_string_lossy().to_string())
    } else {
        crate::acp_runner::resolve_executable_in_environment(binary, &env, Some(&cwd))
            .map(|path| path.to_string_lossy().to_string())
    }
    .ok_or_else(|| {
        "The provider CLI was not found. Install it or check its configured binary path."
            .to_string()
    })?;

    let mut args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    if instance.driver == "opencode" {
        // Upstream: a probe that times out or dies on a signal rejects the
        // sign-in attempt instead of silently downgrading the login args.
        match opencode_probe_standalone(&target, &args, &env, &cwd) {
            Ok(true) => args.push("--standalone".to_string()),
            Ok(false) => {}
            Err(message) => return Err(message),
        }
    }

    Ok(ProviderAuthLaunch {
        instance_id: instance.instance_id.clone(),
        command: target,
        args,
        env,
        cwd: cwd.to_string_lossy().to_string(),
    })
}

fn dirs_home() -> String {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| crate::todo::state_dir())
}

/// Upstream probes `opencode auth login --help` and adds `--standalone` when
/// the help output lists it (`/^\s*--standalone(?:\s|$)/m` over stdout+stderr).
/// A timeout or signalled probe rejects the sign-in attempt upstream.
fn opencode_probe_standalone(
    target: &str,
    args: &[String],
    env: &[(String, String)],
    cwd: &std::path::Path,
) -> Result<bool, String> {
    let probe_failed = || {
        "Unable to check OpenCode's supported sign-in options. Retry signing in.".to_string()
    };
    let mut command = std::process::Command::new(target);
    command.args(args.iter().map(String::as_str).chain(["--help"]));
    command.current_dir(cwd);
    for (key, value) in env {
        command.env(key, value);
    }
    command.stdout(std::process::Stdio::piped());
    command.stderr(std::process::Stdio::piped());
    let mut child = command.spawn().map_err(|_| probe_failed())?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(5_000);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Ok(None) => {
                let _ = child.kill();
                return Err(probe_failed());
            }
            Err(_) => return Err(probe_failed()),
        }
    }
    let output = child.wait_with_output().map_err(|_| probe_failed())?;
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(text.lines().any(standalone_help_line_matches))
}

/// Upstream `/^\s*--standalone(?:\s|$)/m` for one line.
fn standalone_help_line_matches(line: &str) -> bool {
    line.trim_start()
        .strip_prefix("--standalone")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_args_match_upstream_table() {
        assert_eq!(auth_args_for_driver("codex"), Some(&["login"][..]));
        assert_eq!(auth_args_for_driver("claudeAgent"), Some(&["auth", "login"][..]));
        assert_eq!(auth_args_for_driver("cursor"), Some(&["login"][..]));
        assert_eq!(auth_args_for_driver("devin"), Some(&["auth", "login"][..]));
        assert_eq!(auth_args_for_driver("antigravity"), Some(&[][..]));
        assert_eq!(auth_args_for_driver("grok"), Some(&["login"][..]));
        assert_eq!(auth_args_for_driver("droid"), Some(&[][..]));
        assert_eq!(auth_args_for_driver("opencode"), Some(&["auth", "login"][..]));
        assert_eq!(auth_args_for_driver("pi"), Some(&[][..]));
        assert_eq!(auth_args_for_driver("omp"), Some(&[][..]));
    }

    #[test]
    fn cli_commands_match_upstream_table() {
        assert_eq!(cli_command_for_driver("codex"), Some("codex"));
        assert_eq!(cli_command_for_driver("claudeAgent"), Some("claude"));
        assert_eq!(cli_command_for_driver("cursor"), Some("cursor-agent"));
        assert_eq!(cli_command_for_driver("devin"), Some("devin"));
        assert_eq!(cli_command_for_driver("antigravity"), Some("agy"));
        assert_eq!(cli_command_for_driver("grok"), Some("grok"));
        assert_eq!(cli_command_for_driver("droid"), Some("droid"));
        assert_eq!(cli_command_for_driver("opencode"), Some("opencode"));
        assert_eq!(cli_command_for_driver("pi"), Some("pi"));
        assert_eq!(cli_command_for_driver("omp"), Some("omp"));
    }

    #[test]
    fn hex_instance_id_matches_upstream_buffer_hex() {
        assert_eq!(hex_instance_id("codex"), "636f646578");
    }

    #[test]
    fn home_environment_mirrors_windows_profile_variables() {
        if !cfg!(windows) {
            return;
        }
        let env = auth_home_environment("C:\\provider-homes\\gemini\\instance-x");
        let get = |key: &str| {
            env.iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(get("HOME").as_deref(), Some("C:\\provider-homes\\gemini\\instance-x"));
        assert_eq!(get("USERPROFILE").as_deref(), Some("C:\\provider-homes\\gemini\\instance-x"));
        assert_eq!(get("HOMEDRIVE").as_deref(), Some("C:"));
        assert_eq!(get("HOMEPATH").as_deref(), Some("\\provider-homes\\gemini\\instance-x"));
        assert!(get("APPDATA").is_some_and(|value| value.ends_with("Roaming")));
        assert!(get("LOCALAPPDATA").is_some_and(|value| value.ends_with("Local")));
    }

    #[test]
    fn prepare_skips_default_instance_without_environment_boundary() {
        let settings = json!({
            "providerInstances": {
                "devin": {"driver": "devin", "enabled": true}
            }
        });
        assert!(prepare_provider_authentication_settings(&settings, "devin")
            .expect("ok")
            .is_none());
    }

    #[test]
    fn prepare_skips_non_native_drivers() {
        let settings = json!({
            "providerInstances": {
                "codex_work": {
                    "driver": "codex",
                    "enabled": true,
                    "environment": [{"name": "X", "value": "y"}]
                }
            }
        });
        assert!(prepare_provider_authentication_settings(&settings, "codex_work")
            .expect("ok")
            .is_none());
    }

    #[test]
    fn prepare_saves_generated_home_and_is_idempotent() {
        let settings = json!({
            "providerInstances": {
                "devin_work": {"driver": "devin", "enabled": true}
            }
        });
        let patch = prepare_provider_authentication_settings(&settings, "devin_work")
            .expect("ok")
            .expect("patch for a non-default native instance");
        let environment = patch
            .pointer("/providerInstances/devin_work/environment")
            .and_then(Value::as_array)
            .expect("environment entries");
        let home = environment
            .iter()
            .find(|var| var["name"].as_str() == Some("HOME"))
            .expect("HOME entry");
        let home_value = home["value"].as_str().expect("home value");
        assert!(home_value.contains("provider-homes"), "{home_value}");
        assert!(home_value.contains("devin"), "{home_value}");
        assert_eq!(home["sensitive"], json!(false));

        // Applying the patch makes preparation a no-op, upstream's re-entrant
        // conflict resolution.
        let mut patched = settings.clone();
        patched["providerInstances"]["devin_work"]["environment"] =
            json!(environment.iter().cloned().collect::<Vec<_>>());
        assert!(prepare_provider_authentication_settings(&patched, "devin_work")
            .expect("ok")
            .is_none());
    }

    #[test]
    fn prepare_preserves_existing_entries_after_additions() {
        let settings = json!({
            "providerInstances": {
                "agy_team": {
                    "driver": "antigravity",
                    "enabled": true,
                    "environment": [{"name": "CUSTOM", "value": "kept", "sensitive": false}]
                }
            }
        });
        let patch = prepare_provider_authentication_settings(&settings, "agy_team")
            .expect("ok")
            .expect("patch");
        let environment = patch
            .pointer("/providerInstances/agy_team/environment")
            .and_then(Value::as_array)
            .expect("environment entries");
        let custom = environment
            .iter()
            .position(|var| var["name"].as_str() == Some("CUSTOM"))
            .expect("existing entry preserved");
        let home = environment
            .iter()
            .position(|var| var["name"].as_str() == Some("HOME"))
            .expect("HOME added");
        assert!(home < custom, "additions land ahead of existing entries");
        // A configured HOME is never duplicated.
        assert_eq!(
            environment
                .iter()
                .filter(|var| var["name"].as_str() == Some("HOME"))
                .count(),
            1
        );
    }

    #[test]
    fn standalone_help_line_matches_upstream_regex() {
        assert!(standalone_help_line_matches("--standalone"));
        assert!(standalone_help_line_matches("  --standalone"));
        assert!(standalone_help_line_matches("--standalone run without a browser"));
        assert!(!standalone_help_line_matches("--standalone-mode"));
        assert!(!standalone_help_line_matches("use --standalone for this"));
        assert!(!standalone_help_line_matches(""));
    }
}
