//! `projects.provisionFromGitHub` — clone a GitHub repository into the
//! chosen parent directory, reusing the checkout when it already exists.
//! Clone goes through `gh repo clone` when gh is on PATH (it carries the
//! user's auth), else plain `git clone` of the public HTTPS URL.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::todo::WsErr;

fn err(msg: impl Into<String>) -> WsErr {
    WsErr(msg.into(), Some("PROVISION"))
}

fn validation_error(code: &'static str, msg: impl Into<String>) -> WsErr {
    WsErr(msg.into(), Some(code))
}

pub fn handles(tag: &str) -> bool {
    tag == "projects.provisionFromGitHub"
}

pub fn handle(_tag: &str, payload: &Value) -> Result<Value, WsErr> {
    let operation_id = str_req(payload, "operationId")?;
    let repository_input = str_req(payload, "repository")?;
    let destination_parent_input = str_req(payload, "destinationParent")?;
    let directory_name_input = str_req(payload, "directoryName")?;
    let project_id = str_req(payload, "projectId")?;

    let Some(repository) = parse_github_repository_input(&repository_input) else {
        return Err(validation_error(
            "INVALID_REPOSITORY",
            "Enter a GitHub repository as `owner/repository` or a GitHub.com repository URL.",
        ));
    };
    let Some(directory_name) = normalize_project_directory_name(&directory_name_input) else {
        return Err(validation_error(
            "INVALID_DESTINATION",
            "Choose a valid folder name without path separators or reserved characters.",
        ));
    };
    let expanded_parent = expand_home(&destination_parent_input);
    if !is_absolute_upstream(&expanded_parent) {
        return Err(validation_error(
            "INVALID_DESTINATION",
            "Choose an absolute destination folder on the Synara server.",
        ));
    }
    let parent_path = resolve_upstream_path(&expanded_parent);
    if !parent_path.is_dir() {
        return Err(validation_error(
            "INVALID_DESTINATION",
            "The destination folder does not exist or is not a directory.",
        ));
    }
    let parent = parent_path
        .canonicalize()
        .map(normalize_real_path)
        .map_err(|_| {
            validation_error(
                "INVALID_DESTINATION",
                "The destination folder could not be resolved.",
            )
        })?;
    let dest = parent.join(&directory_name);

    let checkout = if dest.exists() {
        verify_existing_destination(&dest, &repository)?
    } else {
        clone(&repository, &dest)?;
        "created"
    };
    let workspace_root = dest
        .canonicalize()
        .map(normalize_real_path)
        .unwrap_or(dest)
        .to_string_lossy()
        .to_string();

    Ok(json!({
        "operationId": operation_id,
        "repository": repository,
        "workspaceRoot": workspace_root,
        "projectId": project_id,
        "checkout": checkout,
    }))
}

fn str_req(payload: &Value, k: &str) -> Result<String, WsErr> {
    payload
        .get(k)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .ok_or_else(|| WsErr(format!("{k} is required"), Some("VALIDATION")))
}

fn parse_github_repository_input(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if crate::pull_requests::valid_repo(trimmed) {
        return Some(trimmed.to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    let prefix = "https://github.com/";
    if !lower.starts_with(prefix) {
        return None;
    }
    let rest = &trimmed[prefix.len()..];
    if rest.chars().any(char::is_whitespace) {
        return None;
    }
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let rest_lower = rest.to_ascii_lowercase();
    let rest = if rest_lower.ends_with(".git") {
        &rest[..rest.len() - ".git".len()]
    } else {
        rest
    };
    let mut parts = rest.split('/');
    if let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) {
        let candidate = format!("{owner}/{name}");
        if crate::pull_requests::valid_repo(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn normalize_project_directory_name(value: &str) -> Option<String> {
    let normalized = value.trim();
    if normalized.is_empty()
        || normalized.len() > 255
        || normalized == "."
        || normalized == ".."
        || normalized.ends_with('.')
        || normalized.ends_with(' ')
        || normalized.chars().any(|c| {
            matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control()
        })
    {
        return None;
    }
    let stem = normalized.split('.').next().unwrap_or(normalized);
    if matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6"
            | "COM7" | "COM8" | "COM9" | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6"
            | "LPT7" | "LPT8" | "LPT9"
    ) {
        return None;
    }
    Some(normalized.to_string())
}

fn is_absolute_upstream(input: &str) -> bool {
    if Path::new(input).is_absolute() {
        return true;
    }
    cfg!(target_os = "windows") && is_drive_rooted_without_drive(input)
}

fn is_drive_rooted_without_drive(input: &str) -> bool {
    let mut chars = input.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first != '/' && first != '\\' {
        return false;
    }
    !matches!(chars.next(), Some('/') | Some('\\'))
}

fn current_drive() -> Option<String> {
    let current = std::env::current_dir().ok()?;
    let text = current.to_string_lossy();
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(text[..2].to_string())
    } else {
        std::env::var("SystemDrive")
            .ok()
            .filter(|drive| drive.len() == 2 && drive.ends_with(':'))
    }
}

fn resolve_upstream_path(input: &str) -> PathBuf {
    if cfg!(target_os = "windows") && is_drive_rooted_without_drive(input) {
        if let Some(drive) = current_drive() {
            return PathBuf::from(format!("{drive}{input}"));
        }
    }
    PathBuf::from(input)
}

fn home_dir() -> String {
    std::env::var("HOME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var("USERPROFILE")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .unwrap_or_else(|| "~".to_string())
}

fn expand_home(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed == "~" {
        return home_dir();
    }
    if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\")) {
        return PathBuf::from(home_dir())
            .join(rest)
            .to_string_lossy()
            .to_string();
    }
    trimmed.to_string()
}

fn normalize_real_path(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    text.strip_prefix("\\\\?\\")
        .map(PathBuf::from)
        .unwrap_or(path)
}

fn verify_existing_destination(dest: &Path, repository: &str) -> Result<&'static str, WsErr> {
    if !dest.is_dir() {
        return Err(validation_error(
            "DESTINATION_CONFLICT",
            "The destination already exists and is not a directory. Choose another folder name.",
        ));
    }
    let output = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(dest)
        .output()
        .map_err(|error| err(format!("git remote get-url failed to launch: {error}")))?;
    let matches = output.status.success()
        && crate::pull_requests::repo_from_remote_url(
            String::from_utf8_lossy(&output.stdout).trim(),
        )
        .is_some_and(|actual| actual.eq_ignore_ascii_case(repository));
    if !matches {
        return Err(validation_error(
            "DESTINATION_CONFLICT",
            "The destination already contains different files or a different repository. Choose another folder name.",
        ));
    }
    Ok("reused")
}

fn clone(repo: &str, dest: &std::path::Path) -> Result<(), WsErr> {
    // Prefer gh (authenticated) and fall back to a public git clone.
    let gh = Command::new("gh")
        .env("GH_HOST", "github.com")
        .args(["repo", "clone", repo])
        .arg(dest)
        .output();
    if let Ok(out) = gh {
        if out.status.success() {
            return Ok(());
        }
        // Fall through to git clone for repos gh cannot reach.
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains("Could not resolve") || stderr.contains("not found") {
            // Try public clone anyway below.
        }
    }
    let url = format!("https://github.com/{repo}.git");
    let out = Command::new("git")
        .args(["clone", "--", &url])
        .arg(dest)
        .output()
        .map_err(|e| err(format!("git clone failed to launch: {e}")))?;
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let _ = std::fs::remove_dir_all(dest);
        Err(err(format!(
            "clone of {repo} failed: {}",
            stderr.trim().chars().take(400).collect::<String>()
        )))
    }
}
