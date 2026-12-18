use super::{
    CliCommandResult, codex_probe_command, cursor_probe_command, provider_probe_command,
    run_command_with_timeout,
};

#[derive(Debug)]
pub(super) enum CliVersionProbeOutcome {
    Missing,
    Failure(String),
    Timeout,
    Nonzero(CliCommandResult),
    Success(CliCommandResult),
}

#[cfg(windows)]
fn invalid_windows_pe_image(path: &std::path::Path) -> bool {
    // `CreateProcess` can remain stuck in the Windows compatibility path for
    // a malformed image. Reject obviously invalid PE files before spawning:
    // upstream still surfaces this as a health-check execution failure, but
    // the probe cannot poison later process creation in the backend.
    if path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_none_or(|extension| !extension.eq_ignore_ascii_case("exe"))
    {
        return false;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return true;
    };
    if bytes.len() < 0x40 || bytes.get(0..2) != Some(b"MZ") {
        return true;
    }
    let pe_offset =
        u32::from_le_bytes([bytes[0x3c], bytes[0x3d], bytes[0x3e], bytes[0x3f]]) as usize;
    pe_offset
        .checked_add(4)
        .is_none_or(|end| end > bytes.len() || bytes[pe_offset..end] != *b"PE\0\0")
}

pub(super) fn is_missing_command_spawn_error(error: &str) -> bool {
    let lower = error.to_lowercase();
    lower.contains("enoent")
        || lower.contains("notfound")
        || lower.contains("program not found")
        || lower.contains("command not found")
        || lower.contains("cannot find the file")
        || lower.contains("(os error 2)")
}

// Check explicit paths before constructing a command. Bare names are
// resolved inside the provider's own environment by the child process.
fn probe_version(
    binary: &str,
    timeout: std::time::Duration,
    command: impl FnOnce() -> std::process::Command,
) -> CliVersionProbeOutcome {
    if let Some(outcome) = precheck_path_version_probe(binary) {
        return outcome;
    }
    match run_command_with_timeout(command(), timeout) {
        Ok(Some(result)) if result.code == 0 => CliVersionProbeOutcome::Success(result),
        Ok(Some(result))
            if cfg!(windows)
                && (result.code == 9009
                    || result
                        .stderr
                        .to_lowercase()
                        .contains("is not recognized as an internal or external command")) =>
        {
            CliVersionProbeOutcome::Missing
        }
        Ok(Some(result)) => CliVersionProbeOutcome::Nonzero(result),
        Ok(None) => CliVersionProbeOutcome::Timeout,
        Err(error) => {
            if is_missing_command_spawn_error(&error) {
                CliVersionProbeOutcome::Missing
            } else {
                CliVersionProbeOutcome::Failure(error)
            }
        }
    }
}

fn precheck_path_version_probe(binary: &str) -> Option<CliVersionProbeOutcome> {
    if !binary.contains('/') && !binary.contains(char::from(92)) {
        return None;
    }
    let path = std::path::Path::new(binary);
    if !path.is_file() {
        return Some(CliVersionProbeOutcome::Missing);
    }
    #[cfg(windows)]
    if invalid_windows_pe_image(path) {
        return Some(CliVersionProbeOutcome::Failure(
            "executable is not a valid Windows PE image".to_string(),
        ));
    }
    None
}

pub(super) fn probe_claude_version(
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
) -> CliVersionProbeOutcome {
    probe_version(binary, std::time::Duration::from_secs(20), || {
        crate::claude_runner::claude_version_command(binary, Some(&instance.instance_id))
    })
}

pub(super) fn probe_provider_cli_version(
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
    timeout: std::time::Duration,
) -> CliVersionProbeOutcome {
    probe_version(binary, timeout, || {
        provider_probe_command(binary, &["--version"], instance, &[])
    })
}

pub(super) fn probe_cursor_version(
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
) -> CliVersionProbeOutcome {
    probe_version(binary, std::time::Duration::from_secs(4), || {
        cursor_probe_command(binary, &["--version"], instance)
    })
}

pub(super) fn probe_antigravity_version(
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
) -> CliVersionProbeOutcome {
    probe_version(binary, std::time::Duration::from_secs(4), || {
        provider_probe_command(
            binary,
            &["--version"],
            instance,
            &[
                ("NO_BROWSER", "true"),
                ("AGY_CLI_DISABLE_AUTO_UPDATE", "true"),
            ],
        )
    })
}

pub(super) fn probe_codex_version(
    binary: &str,
    instance: &crate::provider_instances::ResolvedInstance,
) -> CliVersionProbeOutcome {
    probe_version(binary, std::time::Duration::from_secs(4), || {
        codex_probe_command(binary, &["--version"], instance)
    })
}
