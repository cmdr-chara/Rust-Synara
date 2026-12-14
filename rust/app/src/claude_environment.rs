//! Claude per-account environment isolation, ported from upstream
//! `claudeEnvironment.ts`. Each provider instance gets its own isolated home
//! (`provider-homes/claude/instance-<hex(instanceId)>` under the userdata
//! root) so the CLI's credentials, projects, and sessions never mix across
//! accounts. The default instance keeps the user's real home.

/// Hex-encoded instance scope, upstream `claudeInstanceHomeScope`.
fn instance_scope(provider_instance_id: Option<&str>) -> String {
    match provider_instance_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(id) => format!(
            "instance-{}",
            id.bytes().map(|b| format!("{b:02x}")).collect::<String>()
        ),
        None => "environment-only".to_string(),
    }
}

/// Isolated home path, upstream `claudeIsolatedHomePath`:
/// `<isolationRoot|~/ .synara/userdata>/provider-homes/claude/<scope>`.
pub(crate) fn isolated_home_path(
    userdata_root: &str,
    provider_instance_id: Option<&str>,
) -> String {
    format!(
        "{}/provider-homes/claude/{}",
        userdata_root.trim_end_matches('/'),
        instance_scope(provider_instance_id)
    )
}

/// Expands both `~/account` and Windows-native `~\account` spellings,
/// upstream `expandProviderAccountHomePath`.
pub(crate) fn expand_account_home_path(input: &str, home_dir: &str) -> String {
    if input == "~" {
        return home_dir.to_string();
    }
    if !input.starts_with("~/") && !input.starts_with("~\\") {
        return input.to_string();
    }
    let segments = input[2..]
        .split(['/', '\\'])
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    if segments.is_empty() {
        return home_dir.to_string();
    }
    let mut path = std::path::PathBuf::from(home_dir);
    for segment in segments {
        path.push(segment);
    }
    path.to_string_lossy().into_owned()
}

/// Home environment map, upstream `claudeHomeEnvironment`. On non-Windows it
/// is just HOME; Windows mirrors the profile variables because the CLI can
/// read profile directories outside HOME.
pub(crate) fn home_environment(home_path: &str) -> Vec<(String, String)> {
    let mut environment = vec![("HOME".to_string(), home_path.to_string())];
    #[cfg(windows)]
    {
        environment.push(("USERPROFILE".to_string(), home_path.to_string()));
        let normalized = home_path.replace('/', "\\");
        let app_data = std::path::Path::new(&normalized).join("AppData");
        environment.push((
            "APPDATA".to_string(),
            app_data.join("Roaming").to_string_lossy().into_owned(),
        ));
        environment.push((
            "LOCALAPPDATA".to_string(),
            app_data.join("Local").to_string_lossy().into_owned(),
        ));
        let bytes = normalized.as_bytes();
        if bytes.len() >= 3 && bytes[1] == b':' && bytes[2] == b'\\' {
            environment.push(("HOMEDRIVE".to_string(), normalized[..2].to_string()));
            environment.push(("HOMEPATH".to_string(), normalized[2..].to_string()));
        }
    }
    environment
}

/// Whether an instance needs the isolated home: any explicit per-instance
/// environment or a non-default instance id forces isolation so accounts
/// never share the CLI state, upstream `needsIsolatedInstanceHome`.
pub(crate) fn needs_isolated_home(
    explicit_home: Option<&str>,
    has_instance_environment: bool,
    provider_instance_id: Option<&str>,
    default_instance_id: &str,
) -> bool {
    if explicit_home
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some()
    {
        return false;
    }
    has_instance_environment
        || provider_instance_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|id| id != default_instance_id)
            .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_hex_encodes_instance_id() {
        // "acc" → 61 63 63
        assert_eq!(instance_scope(Some("acc")), "instance-616363");
        assert_eq!(instance_scope(None), "environment-only");
        assert_eq!(instance_scope(Some("  ")), "environment-only");
    }

    #[test]
    fn isolated_path_layout() {
        assert_eq!(
            isolated_home_path("/home/u/.synara/userdata", Some("acc")),
            "/home/u/.synara/userdata/provider-homes/claude/instance-616363"
        );
    }

    #[test]
    fn account_home_expansion_accepts_both_separator_spellings() {
        assert_eq!(expand_account_home_path("~", "C:/Users/u"), "C:/Users/u");
        assert_eq!(
            expand_account_home_path("~/claude/work", "C:/Users/u"),
            std::path::Path::new("C:/Users/u")
                .join("claude")
                .join("work")
                .to_string_lossy()
        );
        assert_eq!(
            expand_account_home_path("~\\claude\\work", "C:/Users/u"),
            std::path::Path::new("C:/Users/u")
                .join("claude")
                .join("work")
                .to_string_lossy()
        );
        assert_eq!(
            expand_account_home_path("C:/elsewhere", "C:/Users/u"),
            "C:/elsewhere"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_home_environment_mirrors_profile_variables() {
        let env = home_environment("C:/provider-homes/work");
        let value = |key: &str| {
            env.iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(value("HOME"), Some("C:/provider-homes/work"));
        assert_eq!(value("USERPROFILE"), Some("C:/provider-homes/work"));
        assert_eq!(
            value("APPDATA"),
            Some("C:\\provider-homes\\work\\AppData\\Roaming")
        );
        assert_eq!(
            value("LOCALAPPDATA"),
            Some("C:\\provider-homes\\work\\AppData\\Local")
        );
        assert_eq!(value("HOMEDRIVE"), Some("C:"));
        assert_eq!(value("HOMEPATH"), Some("\\provider-homes\\work"));
    }

    #[test]
    fn default_instance_needs_no_isolation() {
        assert!(!needs_isolated_home(
            None,
            false,
            Some("default"),
            "default"
        ));
        assert!(needs_isolated_home(None, false, Some("work"), "default"));
        assert!(needs_isolated_home(None, true, Some("default"), "default"));
        assert!(!needs_isolated_home(
            Some("/tmp/x"),
            true,
            Some("work"),
            "default"
        ));
    }
}
