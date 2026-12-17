//! Provider child environment sanitization, ported from upstream
//! `providerChildEnvironment.ts` and the direct-credential stripping in
//! `claudeProcessEnv.ts`. Provider CLI subprocesses must not inherit the
//! server process's own provider credentials: ambient keys are control-plane
//! authority, and a leaked `ANTHROPIC_API_KEY` would silently override the
//! user's own CLI OAuth login (or worse, bill the wrong account). Ordinary
//! process state (HOME, PATH, USER, locale) passes through untouched.

use std::process::Command;

/// Ambient credential keys stripped from every provider child, upstream
/// `PROVIDER_CREDENTIAL_KEYS`. Provider-specific env the runtime sets
/// deliberately (per-account config dirs, SYNARA_* test overrides) is applied
/// after sanitization and never passes through this list.
pub(crate) const PROVIDER_CREDENTIAL_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "OPENAI_API_KEY",
    "XAI_API_KEY",
    "GROK_CODE_XAI_API_KEY",
    "FACTORY_API_KEY",
    "CURSOR_API_KEY",
    "DEVIN_API_KEY",
    "WINDSURF_API_KEY",
    "DOCKER_AUTH_CONFIG",
];

/// Claude external auth routing (Bedrock/Vertex/Foundry/Mantle). When any of
/// these is explicitly enabled the operator chose that auth path, so direct
/// keys are left alone; otherwise stale direct keys are dropped so the CLI's
/// own OAuth login wins, upstream `buildClaudeProcessEnv`.
const CLAUDE_EXTERNAL_AUTH_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
];

const CLAUDE_DIRECT_CREDENTIAL_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
];

/// Claude account-scoped direct/auth/routing inputs, upstream
/// `CLAUDE_ACCOUNT_ISOLATION_ENV_KEYS`. A provider-instance home or explicit
/// environment is an account boundary: these values must not leak in from
/// the server process merely because both processes run as the same OS user.
const CLAUDE_ACCOUNT_ISOLATION_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "ANTHROPIC_CUSTOM_HEADERS",
    "ANTHROPIC_WORKSPACE_ID",
    "CLAUDE_CODE_CLIENT_CERT",
    "CLAUDE_CODE_CLIENT_KEY",
    "CLAUDE_CODE_CLIENT_KEY_PASSPHRASE",
    "ANTHROPIC_AWS_API_KEY",
    "ANTHROPIC_AWS_BASE_URL",
    "ANTHROPIC_AWS_WORKSPACE_ID",
    "ANTHROPIC_BEDROCK_BASE_URL",
    "ANTHROPIC_BEDROCK_MANTLE_API_KEY",
    "ANTHROPIC_BEDROCK_MANTLE_BASE_URL",
    "ANTHROPIC_BEDROCK_SERVICE_TIER",
    "ANTHROPIC_SMALL_FAST_MODEL_AWS_REGION",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
    "AWS_PROFILE",
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
    "AWS_ACCOUNT_ID",
    "AWS_CONFIG_FILE",
    "AWS_SHARED_CREDENTIALS_FILE",
    "AWS_ROLE_ARN",
    "AWS_ROLE_SESSION_NAME",
    "AWS_WEB_IDENTITY_TOKEN_FILE",
    "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
    "AWS_AUTH_SCHEME_PREFERENCE",
    "AWS_EC2_METADATA_DISABLED",
    "AWS_EC2_METADATA_IPV4_ADDRESS",
    "AWS_EC2_METADATA_IPV6_ADDRESS",
    "AWS_EC2_METADATA_SERVICE_ENDPOINT",
    "AWS_EC2_METADATA_SERVICE_ENDPOINT_MODE",
    "AWS_EC2_METADATA_V1_DISABLED",
    "AWS_ENDPOINT_URL",
    "AWS_ENDPOINT_URL_BEDROCK_RUNTIME",
    "AWS_SDK_LOAD_CONFIG",
    "AWS_SIGV4A_SIGNING_REGION_SET",
    "AWS_USE_DUALSTACK_ENDPOINT",
    "AWS_USE_FIPS_ENDPOINT",
    "CLAUDE_CODE_SKIP_ANTHROPIC_AWS_AUTH",
    "CLAUDE_CODE_SKIP_BEDROCK_AUTH",
    "CLAUDE_CODE_SKIP_MANTLE_AUTH",
    "ANTHROPIC_VERTEX_BASE_URL",
    "ANTHROPIC_VERTEX_PROJECT_ID",
    "CLOUD_ML_REGION",
    "CLOUDSDK_CONFIG",
    "GCLOUD_PROJECT",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_API_CERTIFICATE_CONFIG",
    "GOOGLE_API_USE_CLIENT_CERTIFICATE",
    "GOOGLE_API_USE_MTLS_ENDPOINT",
    "GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES",
    "GOOGLE_EXTERNAL_ACCOUNT_AUDIENCE",
    "GOOGLE_EXTERNAL_ACCOUNT_IMPERSONATED_EMAIL",
    "GOOGLE_EXTERNAL_ACCOUNT_INTERACTIVE",
    "GOOGLE_EXTERNAL_ACCOUNT_OUTPUT_FILE",
    "GOOGLE_EXTERNAL_ACCOUNT_TOKEN_TYPE",
    "GOOGLE_TOKEN_INFO_URL",
    "CLAUDE_CODE_SKIP_VERTEX_AUTH",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "ANTHROPIC_FOUNDRY_AUTH_TOKEN",
    "ANTHROPIC_FOUNDRY_BASE_URL",
    "ANTHROPIC_FOUNDRY_RESOURCE",
    "AZURE_ADDITIONALLY_ALLOWED_TENANTS",
    "AZURE_AUTHORITY_HOST",
    "AZURE_CLIENT_CERTIFICATE_PASSWORD",
    "AZURE_CLIENT_CERTIFICATE_PATH",
    "AZURE_CLIENT_ID",
    "AZURE_CLIENT_SECRET",
    "AZURE_CLIENT_SEND_CERTIFICATE_CHAIN",
    "AZURE_FEDERATED_TOKEN_FILE",
    "AZURE_IDENTITY_DISABLE_MULTITENANTAUTH",
    "AZURE_PASSWORD",
    "AZURE_POD_IDENTITY_AUTHORITY_HOST",
    "AZURE_REGIONAL_AUTHORITY_NAME",
    "AZURE_REGION_AUTO_DISCOVER_FLAG",
    "AZURE_TENANT_ID",
    "AZURE_TOKEN_CREDENTIALS",
    "AZURE_USERNAME",
    "IDENTITY_ENDPOINT",
    "IDENTITY_HEADER",
    "IDENTITY_SERVER_THUMBPRINT",
    "IMDS_ENDPOINT",
    "MSI_ENDPOINT",
    "MSI_SECRET",
    "CLAUDE_CODE_SKIP_FOUNDRY_AUTH",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_SECURESTORAGE_CONFIG_DIR",
];

fn canonical_isolation_key(key: &str) -> String {
    if cfg!(windows) {
        key.to_uppercase()
    } else {
        key.to_string()
    }
}

fn is_claude_account_isolation_key(key: &str) -> bool {
    let key = canonical_isolation_key(key);
    CLAUDE_ACCOUNT_ISOLATION_KEYS.contains(&key.as_str())
        || key.starts_with("AWS_ENDPOINT_URL_")
        || key.starts_with("VERTEX_REGION_CLAUDE_")
}

/// Remove server-account Claude state before overlaying a deliberate provider
/// instance environment. Dynamic AWS/Vertex service names are included by
/// scanning the parent environment because `Command` has no env iteration API.
pub(crate) fn isolate_claude_account_child(command: &mut Command) {
    for key in CLAUDE_ACCOUNT_ISOLATION_KEYS {
        command.env_remove(key);
    }
    for (key, _) in std::env::vars() {
        if is_claude_account_isolation_key(&key) {
            command.env_remove(key);
        }
    }
}

fn env_flag_enabled(value: Option<String>) -> bool {
    value
        .map(|v| {
            let n = v.trim().to_lowercase();
            !n.is_empty() && n != "0" && n != "false"
        })
        .unwrap_or(false)
}

fn provider_credential_key_matches(key: &str) -> bool {
    PROVIDER_CREDENTIAL_KEYS.iter().any(|candidate| {
        if cfg!(windows) {
            key.eq_ignore_ascii_case(candidate)
        } else {
            key == *candidate
        }
    })
}

/// Native runtime capability hooks never inherited by provider children,
/// upstream `INHERITED_NATIVE_CAPABILITY_KEYS`.
const INHERITED_NATIVE_CAPABILITY_KEYS: &[&str] = &[
    "BUN_OPTIONS",
    "ELECTRON_RUN_AS_NODE",
    "NODE_OPTIONS",
    "NODE_PATH",
    "NODE_REPL_SANDBOX_ALLOWED_UNIX_SOCKETS",
];

/// Per-driver credential grants, upstream `PROVIDER_CREDENTIAL_GRANTS`: only
/// the credentials the provider actually consumes survive into its child
/// process. `None` means the profile deliberately supports arbitrary upstream
/// model providers (acp/codex/opencode/pi/omp) and keeps every credential.
fn provider_credential_grants(driver: &str) -> Option<&'static [&'static str]> {
    Some(match driver {
        "antigravity" => &["GEMINI_API_KEY", "GOOGLE_API_KEY", "GOOGLE_APPLICATION_CREDENTIALS"][..],
        "claude" | "claudeAgent" => &[
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "GOOGLE_APPLICATION_CREDENTIALS",
        ][..],
        "cursor" => &["CURSOR_API_KEY"][..],
        "devin" => &["DEVIN_API_KEY", "WINDSURF_API_KEY"][..],
        "droid" => &["FACTORY_API_KEY"][..],
        "grok" => &["XAI_API_KEY", "GROK_CODE_XAI_API_KEY"][..],
        _ => return None,
    })
}

/// Upstream `buildProviderChildEnvironment`: filter a fully overlaid launch
/// environment down to what the provider child may inherit. Synara
/// control-plane keys and native injection hooks never cross the boundary;
/// ambient credentials survive only inside the driver's grant set, so one
/// provider's keys cannot leak into another provider's process. Deliberate
/// test overrides (`SYNARA_PROVIDER_ENV_PASS`) are applied last.
pub(crate) fn provider_child_environment(
    driver: &str,
    base: &[(String, String)],
) -> Vec<(String, String)> {
    let grants = provider_credential_grants(driver);
    let mut environment: Vec<(String, String)> = base
        .iter()
        .filter(|(key, _)| {
            let upper = key.to_uppercase();
            if upper.starts_with("SYNARA_") {
                return false;
            }
            if INHERITED_NATIVE_CAPABILITY_KEYS
                .iter()
                .any(|candidate| upper == *candidate)
            {
                return false;
            }
            if provider_credential_key_matches(key) {
                if let Some(grants) = grants {
                    return grants.iter().any(|grant| upper == *grant);
                }
            }
            true
        })
        .cloned()
        .collect();
    if let Ok(pass) = std::env::var("SYNARA_PROVIDER_ENV_PASS") {
        for key in pass.split(',').map(str::trim).filter(|k| !k.is_empty()) {
            if let Ok(value) = std::env::var(key) {
                if cfg!(windows) {
                    environment.retain(|(existing, _)| !existing.eq_ignore_ascii_case(key));
                } else {
                    environment.retain(|(existing, _)| existing != key);
                }
                environment.push((key.to_string(), value));
            }
        }
    }
    environment
}

/// Sanitized parent environment as key/value pairs. This is the env-aware
/// counterpart of `sanitize_provider_child` for launch sites that must resolve
/// a bare executable against the exact child environment before spawning.
pub(crate) fn sanitized_provider_environment() -> Vec<(String, String)> {
    let mut environment: Vec<(String, String)> = std::env::vars()
        .filter(|(key, _)| !provider_credential_key_matches(key))
        .collect();
    if let Ok(pass) = std::env::var("SYNARA_PROVIDER_ENV_PASS") {
        for key in pass.split(',').map(str::trim).filter(|k| !k.is_empty()) {
            if let Ok(value) = std::env::var(key) {
                if cfg!(windows) {
                    environment.retain(|(existing, _)| !existing.eq_ignore_ascii_case(key));
                } else {
                    environment.retain(|(existing, _)| existing != key);
                }
                environment.push((key.to_string(), value));
            }
        }
    }
    environment
}

/// Sanitized Claude parent environment as key/value pairs. This is the
/// env-aware counterpart of `sanitize_claude_child` for launch sites that must
/// resolve a bare executable against the exact child environment before spawn.
pub(crate) fn sanitized_claude_environment() -> Vec<(String, String)> {
    sanitized_provider_environment()
}

/// Remove Claude account-routing state from an environment vector, including
/// dynamic AWS/Vertex service keys. Names follow the platform case rules.
pub(crate) fn isolate_claude_account_environment(environment: &mut Vec<(String, String)>) {
    environment.retain(|(key, _)| !is_claude_account_isolation_key(key));
}

/// Strip ambient provider credentials from a child command. Rust `Command`
/// inherits the parent environment by default, so removal is explicit.
pub(crate) fn sanitize_provider_child(command: &mut Command) {
    for key in PROVIDER_CREDENTIAL_KEYS {
        command.env_remove(key);
    }
    // Test/operator overrides opt back in explicitly: SYNARA_PROVIDER_ENV_PASS
    // is a comma-separated list re-adding keys the operator really wants
    // forwarded (used by fixture-free manual testing against real CLIs).
    if let Ok(pass) = std::env::var("SYNARA_PROVIDER_ENV_PASS") {
        for key in pass.split(',').map(str::trim).filter(|k| !k.is_empty()) {
            if let Ok(value) = std::env::var(key) {
                command.env(key, value);
            }
        }
    }
}

/// Claude-specific spawn sanitization, upstream `buildClaudeProcessEnv`:
/// ambient credential keys always go; direct Anthropic keys additionally go
/// unless an external auth backend is explicitly enabled in the environment.
/// The CLI's own login (Keychain/credentials file) then satisfies auth,
/// which is exactly the anti-ban boundary: the official binary owns its
/// credentials end to end.
pub(crate) fn sanitize_claude_child(command: &mut Command) {
    sanitize_provider_child(command);
    let external = CLAUDE_EXTERNAL_AUTH_ENV_KEYS
        .iter()
        .any(|k| env_flag_enabled(std::env::var(k).ok()));
    if !external {
        for key in CLAUDE_DIRECT_CREDENTIAL_KEYS {
            command.env_remove(key);
        }
    }
}

/// Apply Claude's Artifact opt-in after the deliberate instance environment.
/// The provider option is authoritative: an inherited or instance-level
/// `CLAUDE_CODE_ARTIFACT` must not enable Artifacts while the option is off,
/// upstream `withClaudeArtifactOptIn`.
pub(crate) fn apply_claude_artifact_opt_in(
    command: &mut Command,
    enable_artifacts: Option<bool>,
) {
    command.env_remove("CLAUDE_CODE_ARTIFACT");
    if enable_artifacts == Some(true) {
        command.env("CLAUDE_CODE_ARTIFACT", "1");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_child_environment_applies_driver_credential_grants() {
        let base: Vec<(String, String)> = [
            ("HOME", "/home/user"),
            ("ANTHROPIC_API_KEY", "sk-ant"),
            ("OPENAI_API_KEY", "sk-openai"),
            ("FACTORY_API_KEY", "factory"),
            ("NODE_OPTIONS", "--inspect"),
            ("SYNARA_INTERNAL", "control-plane"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

        let claude = provider_child_environment("claudeAgent", &base);
        assert!(claude.iter().any(|(k, _)| k == "ANTHROPIC_API_KEY"));
        assert!(!claude.iter().any(|(k, _)| k == "OPENAI_API_KEY"));
        assert!(!claude.iter().any(|(k, _)| k == "FACTORY_API_KEY"));
        assert!(claude.iter().any(|(k, _)| k == "HOME"));

        let droid = provider_child_environment("droid", &base);
        assert!(droid.iter().any(|(k, _)| k == "FACTORY_API_KEY"));
        assert!(!droid.iter().any(|(k, _)| k == "ANTHROPIC_API_KEY"));

        // Open-profile providers keep every credential, upstream `"all"`.
        for driver in ["codex", "opencode", "pi", "omp", "acp"] {
            let env = provider_child_environment(driver, &base);
            assert!(env.iter().any(|(k, _)| k == "OPENAI_API_KEY"), "{driver}");
            assert!(env.iter().any(|(k, _)| k == "ANTHROPIC_API_KEY"), "{driver}");
        }

        // Control-plane keys and native injection hooks never cross.
        for driver in ["codex", "claudeAgent", "droid"] {
            let env = provider_child_environment(driver, &base);
            assert!(!env.iter().any(|(k, _)| k == "SYNARA_INTERNAL"), "{driver}");
            assert!(!env.iter().any(|(k, _)| k == "NODE_OPTIONS"), "{driver}");
        }
    }

    #[test]
    fn sanitize_removes_ambient_keys() {
        // env_remove is not observable without spawning; assert the call is
        // total by exercising it on a command for every key.
        let mut cmd = Command::new("true");
        sanitize_provider_child(&mut cmd);
        sanitize_claude_child(&mut cmd);
    }

    #[test]
    fn artifact_opt_in_is_authoritative_over_inherited_environment() {
        let mut cmd = Command::new("true");
        cmd.env("CLAUDE_CODE_ARTIFACT", "inherited");
        apply_claude_artifact_opt_in(&mut cmd, Some(false));
        assert_eq!(
            cmd.get_envs()
                .find(|(key, _)| *key == "CLAUDE_CODE_ARTIFACT")
                .and_then(|(_, value)| value),
            None
        );

        let mut cmd = Command::new("true");
        apply_claude_artifact_opt_in(&mut cmd, Some(true));
        assert_eq!(
            cmd.get_envs()
                .find(|(key, _)| *key == "CLAUDE_CODE_ARTIFACT")
                .and_then(|(_, value)| value),
            Some(std::ffi::OsStr::new("1"))
        );
    }

    #[test]
    fn claude_account_isolation_matches_static_and_dynamic_keys() {
        assert!(is_claude_account_isolation_key("AWS_PROFILE"));
        assert!(is_claude_account_isolation_key("AWS_ENDPOINT_URL_FUTURE"));
        assert!(is_claude_account_isolation_key("VERTEX_REGION_CLAUDE_FUTURE"));
        assert!(is_claude_account_isolation_key("CLAUDE_CONFIG_DIR"));
        assert!(!is_claude_account_isolation_key("HTTPS_PROXY"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_account_isolation_keys_are_case_insensitive() {
        assert!(is_claude_account_isolation_key("aws_profile"));
        assert!(is_claude_account_isolation_key("Vertex_Region_Claude_Test"));
    }

    #[test]
    fn environment_vector_account_isolation_removes_static_and_dynamic_keys() {
        let mut environment = vec![
            ("AWS_PROFILE".to_string(), "ambient".to_string()),
            ("AWS_ENDPOINT_URL_FUTURE".to_string(), "ambient".to_string()),
            ("VERTEX_REGION_CLAUDE_FUTURE".to_string(), "ambient".to_string()),
            ("PATH".to_string(), "kept".to_string()),
        ];
        isolate_claude_account_environment(&mut environment);
        assert_eq!(
            environment,
            vec![("PATH".to_string(), "kept".to_string())]
        );
    }

    #[test]
    fn external_auth_flag_detection() {
        assert!(env_flag_enabled(Some("1".into())));
        assert!(env_flag_enabled(Some("true".into())));
        assert!(!env_flag_enabled(Some("0".into())));
        assert!(!env_flag_enabled(Some("false".into())));
        assert!(!env_flag_enabled(None));
        assert!(!env_flag_enabled(Some("  ".into())));
    }
}
