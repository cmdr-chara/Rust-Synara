use super::{mcp_home_dir, state_dir};

const SAFE_INHERITED_PROBE_ENV_KEYS: &[&str] = &[
    "ALL_PROXY",
    "CI",
    "COLORTERM",
    "COMSPEC",
    "FORCE_COLOR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "LANG",
    "LANGUAGE",
    "NODE_EXTRA_CA_CERTS",
    "NO_COLOR",
    "NO_PROXY",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "GIT_SSL_CAINFO",
    "PATH",
    "PATHEXT",
    "SHELL",
    "SSL_CERT_DIR",
    "SSL_CERT_FILE",
    "SYSTEMROOT",
    "TEMP",
    "TERM",
    "TMP",
    "TMPDIR",
    "TZ",
    "WINDIR",
    "XDG_RUNTIME_DIR",
];

const INHERITED_NATIVE_CAPABILITY_KEYS: &[&str] = &[
    "BUN_OPTIONS",
    "ELECTRON_RUN_AS_NODE",
    "NODE_OPTIONS",
    "NODE_PATH",
    "NODE_REPL_SANDBOX_ALLOWED_UNIX_SOCKETS",
];

const MODEL_PROVIDER_ACCOUNT_ENV_KEYS: &[&str] = &[
    "COPILOT_GITHUB_TOKEN",
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "ANTHROPIC_OAUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "AZURE_OPENAI_API_KEY",
    "DEEPSEEK_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_CLOUD_API_KEY",
    "GROQ_API_KEY",
    "CEREBRAS_API_KEY",
    "XAI_API_KEY",
    "OPENROUTER_API_KEY",
    "AI_GATEWAY_API_KEY",
    "ZAI_API_KEY",
    "MISTRAL_API_KEY",
    "MINIMAX_API_KEY",
    "MINIMAX_CN_API_KEY",
    "MOONSHOT_API_KEY",
    "HF_TOKEN",
    "FIREWORKS_API_KEY",
    "OPENCODE_API_KEY",
    "KIMI_API_KEY",
    "CLOUDFLARE_API_KEY",
    "XIAOMI_API_KEY",
    "XIAOMI_TOKEN_PLAN_CN_API_KEY",
    "XIAOMI_TOKEN_PLAN_AMS_API_KEY",
    "XIAOMI_TOKEN_PLAN_SGP_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "OPENAI_API_BASE",
    "OPENAI_BASE_URL",
    "OPENAI_ORGANIZATION",
    "OPENAI_ORG_ID",
    "OPENAI_PROJECT",
    "AZURE_OPENAI_ENDPOINT",
    "AZURE_OPENAI_API_VERSION",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GCLOUD_PROJECT",
    "CLOUDSDK_CONFIG",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GOOGLE_GENAI_API_VERSION",
    "GOOGLE_GEMINI_BASE_URL",
    "GOOGLE_VERTEX_BASE_URL",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
    "AWS_PROFILE",
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
    "AWS_CONFIG_FILE",
    "AWS_SHARED_CREDENTIALS_FILE",
    "AWS_ROLE_ARN",
    "AWS_ROLE_SESSION_NAME",
    "AWS_WEB_IDENTITY_TOKEN_FILE",
    "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
];

const MODEL_PROVIDER_ACCOUNT_ENV_PREFIXES: &[&str] = &[
    "AI_GATEWAY_",
    "ANTHROPIC_",
    "AWS_",
    "AZURE_OPENAI_",
    "CEREBRAS_",
    "CLOUDFLARE_",
    "COHERE_",
    "COPILOT_",
    "DEEPSEEK_",
    "FIREWORKS_",
    "GEMINI_",
    "GITHUB_",
    "GOOGLE_",
    "GROQ_",
    "HF_",
    "HUGGINGFACE_",
    "KIMI_",
    "MINIMAX_",
    "MISTRAL_",
    "MOONSHOT_",
    "OPENAI_",
    "OPENCODE_",
    "OPENROUTER_",
    "PERPLEXITY_",
    "TOGETHER_",
    "VERCEL_AI_",
    "XAI_",
    "XIAOMI_",
    "ZAI_",
];

const MODEL_PROVIDER_ACCOUNT_ENV_SUFFIXES: &[&str] = &[
    "_ACCESS_TOKEN",
    "_ACCOUNT_ID",
    "_API_KEY",
    "_API_TOKEN",
    "_API_VERSION",
    "_AUTH_TOKEN",
    "_BASE_URL",
    "_BEARER_TOKEN",
    "_CLIENT_SECRET",
    "_DEPLOYMENT_NAME_MAP",
    "_ENDPOINT",
    "_GATEWAY_ID",
    "_ORG_ID",
    "_PROJECT_ID",
    "_RESOURCE_NAME",
];

const PROVIDER_OWNED_PATH_ENV_KEYS: &[&str] = &[
    "HOME",
    "USERPROFILE",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "CURSOR_CONFIG_DIR",
    "GROK_HOME",
    "GROK_AUTH_PATH",
    "PI_CODING_AGENT_DIR",
    "PI_CODING_AGENT_SESSION_DIR",
];

pub(super) fn normalized_probe_env_key(key: &str) -> String {
    if cfg!(windows) {
        key.to_uppercase()
    } else {
        key.to_string()
    }
}

fn insert_probe_env(env: &mut std::collections::BTreeMap<String, String>, key: &str, value: &str) {
    env.insert(normalized_probe_env_key(key), value.to_string());
}

fn current_probe_process_environment() -> std::collections::BTreeMap<String, String> {
    let mut env = std::collections::BTreeMap::new();
    for (key, value) in std::env::vars() {
        insert_probe_env(&mut env, &key, &value);
    }
    env
}

fn probe_environment_from_pairs(
    pairs: &[(String, String)],
) -> std::collections::BTreeMap<String, String> {
    let mut env = std::collections::BTreeMap::new();
    for (key, value) in pairs {
        insert_probe_env(&mut env, key, value);
    }
    env
}

fn probe_credential_key_granted(provider: &str, key: &str) -> bool {
    let key = key.trim().to_uppercase();
    match provider {
        "acp" | "codex" | "opencode" | "pi" | "omp" => true,
        "antigravity" => matches!(
            key.as_str(),
            "GEMINI_API_KEY" | "GOOGLE_API_KEY" | "GOOGLE_APPLICATION_CREDENTIALS"
        ),
        "claudeAgent" | "claude" => matches!(
            key.as_str(),
            "ANTHROPIC_API_KEY"
                | "ANTHROPIC_AUTH_TOKEN"
                | "CLAUDE_CODE_OAUTH_TOKEN"
                | "AWS_ACCESS_KEY_ID"
                | "AWS_SECRET_ACCESS_KEY"
                | "AWS_SESSION_TOKEN"
                | "GOOGLE_APPLICATION_CREDENTIALS"
        ),
        "cursor" => key == "CURSOR_API_KEY",
        "devin" | "devinCloud" => matches!(key.as_str(), "DEVIN_API_KEY" | "WINDSURF_API_KEY"),
        "droid" => key == "FACTORY_API_KEY",
        "grok" => matches!(key.as_str(), "XAI_API_KEY" | "GROK_CODE_XAI_API_KEY"),
        _ => false,
    }
}

fn provider_child_probe_environment(
    provider: &str,
    mut base: std::collections::BTreeMap<String, String>,
) -> std::collections::BTreeMap<String, String> {
    let test_harness = base
        .get(&normalized_probe_env_key("VITEST"))
        .is_some_and(|value| !value.is_empty());
    base.retain(|key, _| {
        if key.starts_with("SYNARA_")
            && !(test_harness
                && (key.starts_with("SYNARA_FAKE_") || key.starts_with("SYNARA_ACP_")))
        {
            return false;
        }
        if INHERITED_NATIVE_CAPABILITY_KEYS.contains(&key.as_str()) {
            return false;
        }
        if crate::provider_env::PROVIDER_CREDENTIAL_KEYS
            .iter()
            .any(|credential| credential.eq_ignore_ascii_case(key))
            && !probe_credential_key_granted(provider, key)
        {
            return false;
        }
        true
    });
    base
}

fn model_provider_account_env_key(key: &str) -> bool {
    MODEL_PROVIDER_ACCOUNT_ENV_KEYS.contains(&key)
        || MODEL_PROVIDER_ACCOUNT_ENV_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
        || MODEL_PROVIDER_ACCOUNT_ENV_SUFFIXES
            .iter()
            .any(|suffix| key.ends_with(suffix))
}

fn provider_account_env_key(driver: &str, raw_key: &str) -> bool {
    let key = raw_key.to_uppercase();
    match driver {
        "cursor" => key == "CURSOR_API_KEY" || key.starts_with("CURSOR_"),
        "antigravity" => {
            matches!(
                key.as_str(),
                "GOOGLE_API_KEY"
                    | "GOOGLE_APPLICATION_CREDENTIALS"
                    | "GOOGLE_CLOUD_PROJECT"
                    | "GOOGLE_CLOUD_LOCATION"
                    | "GOOGLE_CLOUD_QUOTA_PROJECT"
                    | "GCLOUD_PROJECT"
                    | "CLOUDSDK_CONFIG"
                    | "GOOGLE_GEMINI_BASE_URL"
                    | "GOOGLE_VERTEX_BASE_URL"
            ) || key.starts_with("GEMINI_")
                || key.starts_with("GOOGLE_GENAI_")
        }
        "grok" => {
            matches!(
                key.as_str(),
                "XAI_API_KEY" | "XAI_API_BASE_URL" | "GROK_CODE_XAI_API_KEY"
            ) || key.starts_with("XAI_")
                || key.starts_with("GROK_CODE_")
        }
        "opencode" => model_provider_account_env_key(&key),
        "pi" => model_provider_account_env_key(&key) || key.starts_with("PI_"),
        "omp" => {
            model_provider_account_env_key(&key)
                || key.starts_with("PI_")
                || key.starts_with("OMP_")
        }
        _ => false,
    }
}

pub(crate) fn probe_path_is_absolute(value: &str) -> bool {
    if std::path::Path::new(value).is_absolute() {
        return true;
    }
    if cfg!(windows) {
        let chars: Vec<char> = value.chars().take(3).collect();
        return (value.starts_with('/') || value.starts_with('\\'))
            || (chars.len() >= 3
                && chars[0].is_ascii_alphabetic()
                && chars[1] == ':'
                && matches!(chars[2], '\\' | '/'));
    }
    false
}

fn sanitized_selected_probe_environment(
    input: std::collections::BTreeMap<String, String>,
) -> std::collections::BTreeMap<String, String> {
    let mut selected = input;
    for key in PROVIDER_OWNED_PATH_ENV_KEYS {
        let key = normalized_probe_env_key(key);
        if let Some(value) = selected.get(&key).cloned() {
            let trimmed = value.trim();
            if trimmed.is_empty() || !probe_path_is_absolute(trimmed) {
                selected.remove(&key);
            } else if trimmed.len() != value.len() {
                selected.insert(key, trimmed.to_string());
            }
        }
    }
    selected
}

fn expand_probe_account_home_path(input: &str, home_dir: &str) -> String {
    if input == "~" {
        return home_dir.to_string();
    }
    if !input.starts_with("~/") && !input.starts_with("~\\") {
        return input.to_string();
    }
    let mut out = std::path::PathBuf::from(home_dir);
    for segment in input[2..]
        .split(['/', '\\'])
        .filter(|segment| !segment.is_empty())
    {
        out.push(segment);
    }
    out.to_string_lossy().to_string()
}

fn probe_instance_home_scope(instance_id: &str) -> String {
    format!(
        "instance-{}",
        instance_id
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    )
}

pub(crate) fn provider_isolated_probe_home_path(driver: &str, instance_id: &str) -> String {
    let driver_dir = if driver == "antigravity" {
        "gemini"
    } else {
        driver
    };
    let path = std::path::PathBuf::from(state_dir())
        .join("provider-homes")
        .join(driver_dir)
        .join(probe_instance_home_scope(instance_id))
        .to_string_lossy()
        .to_string();
    if cfg!(windows) {
        path.replace('/', "\\")
    } else {
        path
    }
}

fn provider_probe_home_environment(home_path: &str) -> std::collections::BTreeMap<String, String> {
    let mut env = std::collections::BTreeMap::new();
    let home = std::path::PathBuf::from(home_path);
    insert_probe_env(&mut env, "HOME", home_path);
    insert_probe_env(
        &mut env,
        "XDG_CACHE_HOME",
        &home.join(".cache").to_string_lossy(),
    );
    insert_probe_env(
        &mut env,
        "XDG_CONFIG_HOME",
        &home.join(".config").to_string_lossy(),
    );
    insert_probe_env(
        &mut env,
        "XDG_DATA_HOME",
        &home.join(".local").join("share").to_string_lossy(),
    );
    insert_probe_env(
        &mut env,
        "XDG_STATE_HOME",
        &home.join(".local").join("state").to_string_lossy(),
    );
    #[cfg(windows)]
    {
        insert_probe_env(&mut env, "USERPROFILE", home_path);
        let appdata = home.join("AppData");
        insert_probe_env(
            &mut env,
            "APPDATA",
            &appdata.join("Roaming").to_string_lossy(),
        );
        insert_probe_env(
            &mut env,
            "LOCALAPPDATA",
            &appdata.join("Local").to_string_lossy(),
        );
        let chars: Vec<char> = home_path.chars().collect();
        if chars.len() >= 3
            && chars[0].is_ascii_alphabetic()
            && chars[1] == ':'
            && matches!(chars[2], '\\' | '/')
        {
            insert_probe_env(
                &mut env,
                "HOMEDRIVE",
                &chars[..2].iter().collect::<String>(),
            );
            let homepath: String = chars[2..].iter().collect();
            insert_probe_env(&mut env, "HOMEPATH", &homepath);
        }
    }
    env
}

fn private_probe_home_directories(home_path: &str) -> Vec<String> {
    let home = std::path::PathBuf::from(home_path);
    let mut directories = vec![
        home_path.to_string(),
        home.join(".cache").to_string_lossy().to_string(),
        home.join(".config").to_string_lossy().to_string(),
        home.join(".local")
            .join("share")
            .to_string_lossy()
            .to_string(),
        home.join(".local")
            .join("state")
            .to_string_lossy()
            .to_string(),
        home.join(".cursor").to_string_lossy().to_string(),
    ];
    #[cfg(windows)]
    {
        directories.push(
            home.join("AppData")
                .join("Roaming")
                .to_string_lossy()
                .to_string(),
        );
        directories.push(
            home.join("AppData")
                .join("Local")
                .to_string_lossy()
                .to_string(),
        );
    }
    directories
        .into_iter()
        .filter(|directory| probe_path_is_absolute(directory))
        .collect()
}

fn ensure_private_probe_home(home_path: &str) -> Result<(), String> {
    for directory in private_probe_home_directories(home_path) {
        std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

pub(super) fn account_isolated_probe_driver(driver: &str) -> bool {
    matches!(
        driver,
        "antigravity" | "cursor" | "grok" | "opencode" | "pi" | "omp"
    )
}

fn build_provider_probe_environment_with_child_filter(
    driver: &str,
    instance: &crate::provider_instances::ResolvedInstance,
    child_filter_provider: &str,
) -> Result<Vec<(String, String)>, String> {
    build_provider_probe_environment_internal(driver, instance, child_filter_provider, true)
}

fn build_provider_probe_environment_internal(
    driver: &str,
    instance: &crate::provider_instances::ResolvedInstance,
    child_filter_provider: &str,
    prepare_home: bool,
) -> Result<Vec<(String, String)>, String> {
    let selected_pairs = crate::provider_instances::instance_start_environment(instance);
    let mut selected = probe_environment_from_pairs(&selected_pairs);
    if driver == "antigravity" {
        let home_key = normalized_probe_env_key("HOME");
        if let Some(home) = selected.get(&home_key).cloned() {
            selected.insert(
                home_key,
                expand_probe_account_home_path(&home, &mcp_home_dir()),
            );
        }
    }

    if !account_isolated_probe_driver(driver) {
        let mut env = current_probe_process_environment();
        for (key, value) in selected {
            env.insert(key, value);
        }
        return Ok(provider_child_probe_environment(child_filter_provider, env)
            .into_iter()
            .collect());
    }

    let nondefault_instance = instance.instance_id != driver;
    let isolates_account = instance.has_environment || nondefault_instance;
    if !isolates_account {
        let env = current_probe_process_environment();
        return Ok(provider_child_probe_environment(child_filter_provider, env)
            .into_iter()
            .collect());
    }

    let process_env = current_probe_process_environment();
    let mut env = std::collections::BTreeMap::new();
    for (key, value) in &process_env {
        let comparison = key.to_uppercase();
        if SAFE_INHERITED_PROBE_ENV_KEYS.contains(&comparison.as_str())
            || comparison.starts_with("LC_")
        {
            env.insert(key.clone(), value.clone());
        }
    }
    env.retain(|key, _| !provider_account_env_key(driver, key));

    let selected = sanitized_selected_probe_environment(selected);
    let home_key = normalized_probe_env_key("HOME");
    let userprofile_key = normalized_probe_env_key("USERPROFILE");
    let selected_home = selected
        .get(&home_key)
        .or_else(|| selected.get(&userprofile_key))
        .cloned();
    let home_path = selected_home
        .clone()
        .unwrap_or_else(|| provider_isolated_probe_home_path(driver, &instance.instance_id));
    if selected_home.is_none() && prepare_home {
        ensure_private_probe_home(&home_path)?;
    }
    for (key, value) in provider_probe_home_environment(&home_path) {
        env.insert(key, value);
    }
    if driver == "cursor" {
        let cursor_dir = std::path::PathBuf::from(&home_path)
            .join(".cursor")
            .to_string_lossy()
            .to_string();
        insert_probe_env(&mut env, "CURSOR_CONFIG_DIR", &cursor_dir);
    }

    for (key, value) in selected {
        env.insert(key, value);
    }

    if driver == "cursor" {
        insert_probe_env(&mut env, "AGENT_CLI_CREDENTIAL_STORE", "file");
    } else if driver == "antigravity" {
        insert_probe_env(&mut env, "AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "true");
    } else if driver == "grok" {
        let effective_home = env
            .get(&home_key)
            .or_else(|| env.get(&userprofile_key))
            .cloned();
        if let Some(effective_home) = effective_home {
            let grok_home_key = normalized_probe_env_key("GROK_HOME");
            if !env.contains_key(&grok_home_key) {
                let grok_home = std::path::PathBuf::from(&effective_home)
                    .join(".grok")
                    .to_string_lossy()
                    .to_string();
                env.insert(grok_home_key.clone(), grok_home);
            }
            let auth_key = normalized_probe_env_key("GROK_AUTH_PATH");
            if !env.contains_key(&auth_key) {
                if let Some(grok_home) = env.get(&grok_home_key).cloned() {
                    let auth_path = std::path::PathBuf::from(grok_home)
                        .join("auth.json")
                        .to_string_lossy()
                        .to_string();
                    env.insert(auth_key, auth_path);
                }
            }
        }
    }

    Ok(provider_child_probe_environment(child_filter_provider, env)
        .into_iter()
        .collect())
}

pub(super) fn build_provider_probe_environment(
    driver: &str,
    instance: &crate::provider_instances::ResolvedInstance,
) -> Result<Vec<(String, String)>, String> {
    build_provider_probe_environment_with_child_filter(driver, instance, driver)
}

/// Prepared child environment for an ACP provider launch. Cursor and Grok use
/// upstream's generic ACP final environment filter; the other dedicated
/// adapters pre-filter with their provider-specific credential grant first.
pub(crate) fn provider_process_environment(
    instance: &crate::provider_instances::ResolvedInstance,
) -> Result<Vec<(String, String)>, String> {
    let child_filter_provider = match instance.driver.as_str() {
        "cursor" | "grok" => "acp",
        driver => driver,
    };
    build_provider_probe_environment_with_child_filter(
        &instance.driver,
        instance,
        child_filter_provider,
    )
}

/// Environment-only metadata probe matching upstream `buildProviderProcessEnv`
/// with `skipHomePreparation: true`: the same isolated home and selected
/// environment, without creating directories as a side effect.
pub(crate) fn provider_fingerprint_environment(
    instance: &crate::provider_instances::ResolvedInstance,
) -> Result<Vec<(String, String)>, String> {
    let child_filter_provider = match instance.driver.as_str() {
        "cursor" | "grok" => "acp",
        driver => driver,
    };
    build_provider_probe_environment_internal(
        &instance.driver,
        instance,
        child_filter_provider,
        false,
    )
}

pub(super) fn provider_probe_command_from_environment(
    mut command: std::process::Command,
    args: &[&str],
    extra_environment: &[(&str, &str)],
) -> std::process::Command {
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (key, value) in extra_environment {
        command.env(key, value);
    }
    command
}

pub(super) fn provider_probe_command(
    binary: &str,
    args: &[&str],
    instance: &crate::provider_instances::ResolvedInstance,
    extra_environment: &[(&str, &str)],
) -> std::process::Command {
    let environment =
        build_provider_probe_environment(&instance.driver, instance).unwrap_or_else(|_| Vec::new());
    provider_probe_command_from_environment(
        crate::acp_runner::provider_process_command_in_environment(binary, &environment, None),
        args,
        extra_environment,
    )
}
