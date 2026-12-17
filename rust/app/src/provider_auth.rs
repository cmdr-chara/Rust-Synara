//! Provider account authentication launches for terminal sign-in windows.
//!
//! Port of upstream `terminal/providerAuthentication.ts`: resolve the exact
//! command, arguments, environment, and cwd for one provider account's
//! sign-in entry point. The server — never the renderer — selects the entry
//! point, so a terminal open carrying `providerAuthInstanceId` can only run
//! the upstream-defined login command for that account.

use serde_json::Value;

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

/// Resolve the authentication launch for one provider account. Upstream
/// `resolveProviderAuthenticationLaunch`: the binary comes from the instance
/// `binaryPath` or the driver CLI lookup, the environment isolates provider
/// credentials and account homes, and the cwd is a private per-account root.
pub(crate) fn resolve_provider_authentication_launch(
    instance_id: &str,
) -> Result<ProviderAuthLaunch, String> {
    let settings = crate::server_settings::current();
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

    // Environment: sanitized provider boundary first, then the deliberate
    // instance configuration, then the account home mirror. Credentials
    // written by the login land where probes and sessions read them.
    let mut env = crate::provider_env::sanitized_provider_environment();
    for (key, value) in instance_start_environment(&instance) {
        upsert_env(&mut env, &key, value);
    }

    let home_dir = dirs_home();
    let state_dir = crate::todo::state_dir();
    let configured_home = crate::provider_instances::instance_home_path(&instance)
        .map(|value| expand_home_path(&value, &home_dir));
    let env_home = env
        .iter()
        .find(|(key, _)| canonical_env_key(key) == canonical_env_key("HOME"))
        .map(|(_, value)| value.clone())
        .or_else(|| {
            env.iter()
                .find(|(key, _)| canonical_env_key(key) == canonical_env_key("USERPROFILE"))
                .map(|(_, value)| value.clone())
        });
    let generated_home = if configured_home.is_none() && env_home.is_none() && !instance.is_default
    {
        let kind = match instance.driver.as_str() {
            "antigravity" => "gemini",
            "droid" => "kilo",
            "devin" => "devin",
            other => other,
        };
        let generated = std::path::Path::new(&state_dir)
            .join("provider-homes")
            .join(kind)
            .join(format!("instance-{}", hex_instance_id(&instance.instance_id)));
        ensure_private_directory(&generated)?;
        Some(generated.to_string_lossy().to_string())
    } else {
        None
    };
    if let Some(home) = configured_home.or(env_home).or(generated_home) {
        for (key, value) in auth_home_environment(&home) {
            upsert_env(&mut env, &key, value);
        }
    }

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
    if instance.driver == "opencode" && opencode_supports_standalone(&target, &args, &env, &cwd) {
        args.push("--standalone".to_string());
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
/// supported. A timeout or failure simply keeps the default args.
fn opencode_supports_standalone(
    target: &str,
    args: &[String],
    env: &[(String, String)],
    cwd: &std::path::Path,
) -> bool {
    let mut command = std::process::Command::new(target);
    command.args(args.iter().map(String::as_str).chain(["--help"]));
    command.current_dir(cwd);
    for (key, value) in env {
        command.env(key, value);
    }
    command.stdout(std::process::Stdio::piped());
    command.stderr(std::process::Stdio::piped());
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(5_000);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Ok(None) => {
                let _ = child.kill();
                return false;
            }
            Err(_) => return false,
        }
    }
    let Ok(output) = child.wait_with_output() else {
        return false;
    };
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    text.lines()
        .any(|line| line.trim_start().starts_with("--standalone"))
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
}
