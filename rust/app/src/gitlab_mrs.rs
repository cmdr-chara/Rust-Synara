//! GitLab merge-request support mirroring the `pullRequests.*` read/action
//! surface for repositories whose remote is not GitHub. Community invention
//! (upstream t3code has no GitLab support): there is no upstream reference
//! implementation, so the contract mirrored here is the *response shape* the
//! shell already consumes, populated from GitLab REST v4 JSON.
//!
//! Repository identity encoding: GitHub repos stay `owner/name` (two path
//! segments). GitLab repos encode as `host/group[/subgroup...]/name` (three
//! or more segments, first segment the host), which keeps nested groups
//! representable and self-hosted instances addressable. Detection keying on
//! segment count is unambiguous because GitHub forbids `/` inside owner and
//! repo names.
//!
//! All transport goes through the `glab` CLI exactly like the GitHub paths
//! use `gh`, so the user's own authentication and host configuration apply
//! without the app ever touching tokens. Untestable end-to-end without a
//! GitLab instance; normalization logic carries unit tests from REST v4
//! fixtures instead.

use serde_json::{json, Value};
use std::process::{Command, Stdio};

use crate::git_domain::run as git;
use crate::todo::WsErr;

fn err(message: impl Into<String>) -> WsErr {
    WsErr(message.into(), None)
}

fn get<'a>(v: &'a Value, k: &str) -> &'a Value {
    v.get(k).unwrap_or(&Value::Null)
}
fn str_at<'a>(v: &'a Value, k: &str) -> &'a str {
    get(v, k).as_str().unwrap_or("")
}
fn opt_str(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

// ---------------------------------------------------------------------------
// repository identity
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GitLabProjectRef {
    pub(crate) host: String,
    pub(crate) path: String,
}

fn host_without_port(host: &str) -> &str {
    host.rsplit_once(':')
        .filter(|(_, port)| !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()))
        .map(|(base, _)| base)
        .unwrap_or(host)
}

fn valid_host_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 63
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
}

fn normalize_host(host: &str) -> Option<String> {
    let normalized = host.trim().to_lowercase();
    let (base, port) = match normalized.rsplit_once(':') {
        Some((base, port)) if !port.is_empty() && port.len() <= 5 && port.chars().all(|c| c.is_ascii_digit()) => {
            (base, Some(port))
        }
        _ => (normalized.as_str(), None),
    };
    if base.is_empty() || !base.contains('.') {
        return None;
    }
    if !base.split('.').all(valid_host_label) {
        return None;
    }
    Some(match port {
        Some(port) => format!("{base}:{port}"),
        None => base.to_string(),
    })
}

fn valid_path_segment(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    !bytes.is_empty()
        && (bytes[0].is_ascii_alphanumeric() || bytes[0] == b'_')
        && bytes.iter().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(*byte, b'_' | b'.' | b'-')
        })
        && !segment.ends_with('.')
}

fn normalize_path(path: &str) -> Option<String> {
    let trimmed = path
        .trim()
        .trim_start_matches('/')
        .trim_end_matches('/')
        .to_string();
    let trimmed = if trimmed.len() >= 4 && trimmed[trimmed.len() - 4..].eq_ignore_ascii_case(".git") {
        trimmed[..trimmed.len() - 4].to_string()
    } else {
        trimmed
    };
    let segments: Vec<&str> = trimmed.split('/').collect();
    if segments.len() < 2 || !segments.iter().all(|segment| valid_path_segment(segment)) {
        return None;
    }
    Some(segments.join("/"))
}

fn project_ref(host: Option<String>, path: Option<String>) -> Option<GitLabProjectRef> {
    let host = host?;
    let path = path?;
    if matches!(host_without_port(&host), "github.com" | "www.github.com") {
        return None;
    }
    Some(GitLabProjectRef { host, path })
}

fn decode_uri_component(input: &str) -> Option<String> {
    fn hex(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let input = input.as_bytes();
    let mut output = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        if input[index] != b'%' {
            output.push(input[index]);
            index += 1;
            continue;
        }
        if index + 2 >= input.len() {
            return None;
        }
        output.push((hex(input[index + 1])? << 4) | hex(input[index + 2])?);
        index += 3;
    }
    String::from_utf8(output).ok()
}

/// Parse a git remote URL into the upstream GitLab project reference. HTTP(S),
/// SSH, and scp-like syntax are accepted; whether the host is actually GitLab
/// is decided separately through likely-host/authenticated-host checks.
pub(crate) fn parse_gitlab_remote_url(url: &str) -> Option<GitLabProjectRef> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }

    static SCP_LIKE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(?:[^@/\s]+@)?([^:/\s]+):([^\s]+)$").unwrap()
    });
    if let Some(captures) = SCP_LIKE.captures(trimmed) {
        let path = captures.get(2)?.as_str();
        if !path.starts_with('/') {
            return project_ref(normalize_host(captures.get(1)?.as_str()), normalize_path(path));
        }
    }

    let parsed = reqwest::Url::parse(trimmed).ok()?;
    let protocol = parsed.scheme().to_ascii_lowercase();
    let is_web = protocol == "https" || protocol == "http";
    let is_ssh = matches!(protocol.as_str(), "ssh" | "git+ssh" | "ssh+git");
    if !is_web && !is_ssh {
        return None;
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return None;
    }
    let host_name = parsed.host_str()?;
    let host = if is_web {
        match parsed.port() {
            Some(port) => format!("{host_name}:{port}"),
            None => host_name.to_string(),
        }
    } else {
        host_name.to_string()
    };
    let path = decode_uri_component(parsed.path())?;
    project_ref(normalize_host(&host), normalize_path(&path))
}

pub(crate) fn gitlab_repository_reference(project: &GitLabProjectRef) -> String {
    format!("{}/{}", project.host, project.path)
}

pub(crate) fn parse_gitlab_repository_reference(reference: &str) -> Option<GitLabProjectRef> {
    let trimmed = reference.trim();
    let separator = trimmed.find('/')?;
    if separator == 0 {
        return None;
    }
    project_ref(
        normalize_host(&trimmed[..separator]),
        normalize_path(&trimmed[separator + 1..]),
    )
}

pub(crate) fn is_likely_gitlab_host(host: &str) -> bool {
    host_without_port(host.trim().to_lowercase().as_str())
        .split('.')
        .any(|label| label.starts_with("gitlab"))
}

/// A repository string is GitLab only when it is a valid upstream
/// `host/namespace…/project` reference. GitHub `owner/repo` owners cannot
/// contain a dot, so the forms stay unambiguous.
pub fn is_gitlab_repo(repo: &str) -> bool {
    parse_gitlab_repository_reference(repo).is_some()
}

/// Split a GitLab repository encoding into (host, project path).
pub fn split_repo(repo: &str) -> Option<(String, String)> {
    parse_gitlab_repository_reference(repo).map(|project| (project.host, project.path))
}

/// Backwards-compatible string form of `parse_gitlab_remote_url`.
pub fn repo_from_gitlab_remote(url: &str) -> Option<String> {
    parse_gitlab_remote_url(url).map(|project| gitlab_repository_reference(&project))
}


/// Apply the upstream `glab` process environment: user configuration and the
/// keyring remain visible, while host/token/Git repository overrides are stripped.
fn configure_glab_process(command: &mut Command, ceiling: &str, host: &str) {
    const GLAB_ENV_OVERRIDES: &[&str] = &[
        "API_PROTOCOL",
        "CA_CERT",
        "CI_JOB_TOKEN",
        "CLIENT_CERT",
        "CLIENT_KEY",
        "GIT_CEILING_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_DIR",
        "GIT_DISCOVERY_ACROSS_FILESYSTEM",
        "GIT_WORK_TREE",
        "GITLAB_ACCESS_TOKEN",
        "GITLAB_API_HOST",
        "GITLAB_CI",
        "GITLAB_CLIENT_ID",
        "GITLAB_HOST",
        "GITLAB_REPO",
        "GITLAB_TOKEN",
        "GITLAB_URI",
        "GLAB_API_PROTOCOL",
        "GLAB_CA_CERT",
        "GLAB_CLIENT_CERT",
        "GLAB_CLIENT_CERT_PASSWORD",
        "GLAB_CLIENT_KEY",
        "GLAB_ENABLE_CI_AUTOLOGIN",
        "GLAB_IS_OAUTH2",
        "GLAB_NO_PROMPT",
        "GLAB_PROXY",
        "GLAB_SKIP_TLS_VERIFY",
        "GL_HOST",
        "JOB_TOKEN",
        "NO_COLOR",
        "NO_PROMPT",
        "OAUTH_TOKEN",
        "OAUTH2_EXPIRY_DATE",
        "OAUTH2_REFRESH_TOKEN",
        "REFRESH_TOKEN",
        "SKIP_TLS_VERIFY",
    ];
    command.env_clear();
    for (key, value) in std::env::vars_os() {
        let blocked = key
            .to_str()
            .map(|key| {
                let upper = key.to_ascii_uppercase();
                GLAB_ENV_OVERRIDES.contains(&upper.as_str())
            })
            .unwrap_or(false);
        if !blocked {
            command.env(&key, &value);
        }
    }
    command
        .env("GIT_CEILING_DIRECTORIES", ceiling)
        .env("GITLAB_HOST", host)
        .env("GLAB_NO_PROMPT", "true")
        .env("NO_PROMPT", "true")
        .env("NO_COLOR", "1");
}

fn isolated_glab_directory(host: &str) -> Option<(std::path::PathBuf, String)> {
    let directory = std::env::temp_dir().join(format!(
        "synara-glab-{}",
        crate::os_random::uuid_v4()
    ));
    std::fs::create_dir(&directory).ok()?;
    let directory = directory.canonicalize().unwrap_or(directory);
    let ceiling = directory.parent()?.to_string_lossy().to_string();
    #[cfg(windows)]
    let delimiter = ';';
    #[cfg(not(windows))]
    let delimiter = ':';
    if ceiling.contains(delimiter) {
        let _ = std::fs::remove_dir(&directory);
        return None;
    }
    let _ = host;
    Some((directory, ceiling))
}

/// Upstream `glab auth status --hostname host`: only a successful, non-timed-out
/// probe means the custom host is authenticated. Errors and missing `glab` are false.
pub(crate) fn is_authenticated_gitlab_host(host: &str) -> bool {
    let Some((cwd, ceiling)) = isolated_glab_directory(host) else {
        return false;
    };
    let mut command = Command::new("glab");
    command
        .args(["auth", "status", "--hostname", host])
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_glab_process(&mut command, &ceiling, host);
    let output = crate::process_command::run_command_capture_with_timeout(
        command,
        std::time::Duration::from_secs(10),
        None,
        Default::default(),
    );
    let _ = std::fs::remove_dir_all(&cwd);
    output.is_ok_and(|output| output.code == 0 && !output.timed_out)
}

/// The first remote in preference order that points at GitLab: GitLab.com, a
/// host named after GitLab, or another host `glab` is signed in to.
pub(crate) fn resolve_gitlab_project_with<F>(
    remote_urls: &[&str],
    mut is_authenticated_host: F,
) -> Option<GitLabProjectRef>
where
    F: FnMut(&str) -> bool,
{
    for url in remote_urls {
        let Some(project) = parse_gitlab_remote_url(url) else {
            continue;
        };
        if is_likely_gitlab_host(&project.host) || is_authenticated_host(&project.host) {
            return Some(project);
        }
    }
    None
}

/// Resolve a workspace's preferred GitLab remote using the same remote
/// preference order as upstream repository discovery. Discovery failures mean
/// no GitLab source; the GitHub inventory owns reporting that repository error.
pub(crate) fn resolve_gitlab_project_in_cwd(cwd: &str) -> Option<GitLabProjectRef> {
    let remotes = crate::pull_requests::preferred_remotes(cwd).ok()?;
    let urls: Vec<&str> = remotes
        .iter()
        .map(|remote| remote.configured_url.as_str())
        .collect();
    resolve_gitlab_project_with(&urls, is_authenticated_gitlab_host)
}

/// Resolve repositories for a working copy: GitHub remotes keep the legacy
/// `owner/name` form, every other host becomes a GitLab-encoded repo.
pub fn gitlab_repos_in_cwd(cwd: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(remotes) = git(cwd, &["remote"])
        && let Ok(text) = String::from_utf8(remotes.stdout.clone())
    {
        for name in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if let Ok(url) = git(cwd, &["remote", "get-url", name])
                && let Ok(url) = String::from_utf8(url.stdout.clone())
                && let Some(repo) = repo_from_gitlab_remote(&url)
                && !out.contains(&repo)
            {
                out.push(repo);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// glab plumbing
// ---------------------------------------------------------------------------

fn glab(args: &[String], cwd: &str, fallback: &str) -> Result<Value, WsErr> {
    let output = Command::new("glab")
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| err(format!("glab CLI is not installed or failed to launch ({e})")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(err(format!(
            "{fallback}: {}",
            stderr.lines().next().unwrap_or("unknown glab error")
        )));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|e| err(format!("{fallback}: glab returned invalid JSON ({e})")))
}

/// URL-encode a project path for REST v4 (`/` becomes `%2F`).
fn enc_path(path: &str) -> String {
    path.replace('%', "%25")
        .replace('/', "%2F")
        .replace(' ', "%20")
}

fn api_get(host: &str, path: &str, cwd: &str, fallback: &str) -> Result<Value, WsErr> {
    glab(
        &[
            "api".into(),
            "--hostname".into(),
            host.into(),
            path.into(),
        ],
        cwd,
        fallback,
    )
}

fn api_write(
    host: &str,
    method: &str,
    path: &str,
    fields: &[(&str, &str)],
    cwd: &str,
    fallback: &str,
) -> Result<Value, WsErr> {
    let mut args: Vec<String> = vec![
        "api".into(),
        "--hostname".into(),
        host.into(),
        "--method".into(),
        method.into(),
        path.into(),
    ];
    for (k, v) in fields {
        args.push("-f".into());
        args.push(format!("{k}={v}"));
    }
    glab(&args, cwd, fallback)
}

// ---------------------------------------------------------------------------
// normalization — GitLab REST v4 shapes onto the pullRequests contract
// ---------------------------------------------------------------------------

fn actor(node: &Value) -> Value {
    let login = str_at(node, "username");
    json!({
        "login": login,
        "name": opt_str(get(node, "name")),
        "avatarUrl": if str_at(node, "avatar_url").is_empty() {
            Value::Null
        } else {
            json!(str_at(node, "avatar_url"))
        },
    })
}

/// opened/merged/closed → open/merged/closed (the shell's vocabulary).
fn mr_state(mr: &Value) -> &'static str {
    match str_at(mr, "state") {
        "opened" => "open",
        "merged" => "merged",
        "closed" => "closed",
        _ => "open",
    }
}

/// detailed_merge_status → the mergeability vocabulary the shell uses.
fn mergeability(raw: &str) -> &'static str {
    match raw {
        "mergeable" | "ci_must_pass" | "not_open" => "mergeable",
        "draft_status" | "discussions_not_resolved" | "blocking_discussions" => "blocked",
        "conflict" => "conflicting",
        "checking" | "unchecked" | "ci_still_running" => "unknown",
        _ => "unknown",
    }
}

/// Pipeline state → the check-rollup entry shape of normalize_checks.
fn normalize_pipeline(mr: &Value) -> Vec<Value> {
    let pipeline = get(mr, "head_pipeline");
    if pipeline.is_null() {
        return Vec::new();
    }
    let status = str_at(pipeline, "status");
    let (state, conclusion) = match status {
        "success" => ("COMPLETED", Some("SUCCESS")),
        "failed" => ("COMPLETED", Some("FAILURE")),
        "canceled" => ("COMPLETED", Some("CANCELLED")),
        "running" | "pending" | "preparing" => ("IN_PROGRESS", None),
        _ => ("QUEUED", None),
    };
    vec![json!({
        "name": "pipeline",
        "state": state,
        "conclusion": conclusion,
        "url": opt_str(get(pipeline, "web_url")),
    })]
}

fn normalize_notes(notes: &[Value]) -> Vec<Value> {
    notes
        .iter()
        .filter(|n| !get(n, "system").as_bool().unwrap_or(false))
        .map(|n| {
            json!({
                "author": actor(get(n, "author")),
                "body": str_at(n, "body"),
                "createdAt": str_at(n, "created_at"),
                "url": Value::Null,
            })
        })
        .collect()
}

/// Build the detail response the shell consumes, from the MR object plus its
/// notes. Mirrors the key set of pull_requests::detail.
pub fn normalize_detail(
    mr: &Value,
    notes: &[Value],
    repo: &str,
    project_id: &str,
    project_title: &str,
    workspace_root: &str,
) -> Value {
    let mut comments = normalize_notes(notes);
    comments.sort_by(|a, b| str_at(a, "createdAt").cmp(str_at(b, "createdAt")));
    let merge_raw = str_at(mr, "detailed_merge_status");
    json!({
        "projectId": project_id,
        "projectTitle": project_title,
        "workspaceRoot": workspace_root,
        "repository": repo,
        "number": get(mr, "iid").as_i64().unwrap_or(0),
        "title": str_at(mr, "title"),
        "body": str_at(mr, "description"),
        "url": str_at(mr, "web_url"),
        "author": actor(get(mr, "author")),
        "state": mr_state(mr),
        "isDraft": get(mr, "draft").as_bool().unwrap_or(false),
        "mergeable": merge_raw,
        "mergeability": mergeability(merge_raw),
        "mergeStateStatus": merge_raw,
        "reviewDecision": Value::Null,
        "additions": 0,
        "deletions": 0,
        "changedFiles": get(mr, "changes_count").as_str().and_then(|c| c.parse().ok()).unwrap_or(0),
        "headBranch": str_at(mr, "source_branch"),
        "baseBranch": str_at(mr, "target_branch"),
        "createdAt": str_at(mr, "created_at"),
        "updatedAt": str_at(mr, "updated_at"),
        "mergedAt": opt_str(get(mr, "merged_at")),
        "closedAt": opt_str(get(mr, "closed_at")),
        "maintainerCanModify": get(mr, "allow_maintainer_to_push").as_bool().unwrap_or(false),
        "reviewers": get(mr, "reviewers").as_array().cloned().unwrap_or_default()
            .iter().map(actor).collect::<Vec<_>>(),
        "labels": get(mr, "labels").as_array().cloned().unwrap_or_default()
            .iter().map(|l| json!({"name": l.as_str().unwrap_or(""), "color": Value::Null}))
            .collect::<Vec<_>>(),
        "checks": normalize_pipeline(mr),
        "comments": comments,
        "commentsTruncated": false,
        "commentsIncomplete": false,
        "commits": [],
        "mergeCapabilities": {
            "merge": mergeability(merge_raw) == "mergeable",
            "squash": mergeability(merge_raw) == "mergeable",
            "rebase": false,
        },
        "stack": Value::Null,
        "stackMetadataIncomplete": false,
        "forge": "gitlab",
    })
}

// ---------------------------------------------------------------------------
// read-only issue transport for githubInbox
// ---------------------------------------------------------------------------

fn project_web_url(repo: &str) -> Option<String> {
    let (host, path) = split_repo(repo)?;
    Some(format!("https://{host}/{path}"))
}

/// List issues through `glab` without ever holding a token in Synara. Output is
/// the raw REST-like JSON array produced by the CLI; normalization lives in
/// github_inbox beside the GitHub row normalization.
pub fn list_issues(
    repo: &str,
    state: &str,
    sort: &str,
    cwd: &str,
) -> Result<(Vec<Value>, bool), WsErr> {
    let web = project_web_url(repo).ok_or_else(|| err("invalid GitLab repository encoding"))?;
    let mut args = vec![
        "issue".into(),
        "list".into(),
        "--repo".into(),
        web,
        "--output".into(),
        "json".into(),
        "--per-page".into(),
        "100".into(),
        "--order".into(),
        if sort == "created" {
            "created_at"
        } else {
            "updated_at"
        }
        .into(),
        "--sort".into(),
        "desc".into(),
    ];
    if state == "closed" {
        args.push("--closed".into());
    }
    let value = glab(&args, cwd, "Failed to list GitLab issues")?;
    let issues = value.as_array().cloned().unwrap_or_default();
    let truncated = issues.len() >= 100;
    Ok((issues, truncated))
}

/// Read one issue. Comments intentionally stay in GitLab for the read-only
/// panel; `user_notes_count` preserves the fact that more discussion exists.
pub fn issue_view(repo: &str, number: i64, cwd: &str) -> Result<Value, WsErr> {
    let web = project_web_url(repo).ok_or_else(|| err("invalid GitLab repository encoding"))?;
    glab(
        &[
            "issue".into(),
            "view".into(),
            number.to_string(),
            "--repo".into(),
            web,
            "--output".into(),
            "json".into(),
        ],
        cwd,
        "Failed to load GitLab issue",
    )
}

// ---------------------------------------------------------------------------
// endpoints
// ---------------------------------------------------------------------------

pub fn detail(
    repo: &str,
    number: i64,
    cwd: &str,
    project_id: &str,
    project_title: &str,
) -> Result<Value, WsErr> {
    let (host, path) = split_repo(repo).ok_or_else(|| err("invalid GitLab repository encoding"))?;
    let enc = enc_path(&path);
    let mr = api_get(
        &host,
        &format!("projects/{enc}/merge_requests/{number}"),
        cwd,
        "Failed to load merge request",
    )?;
    let notes = api_get(
        &host,
        &format!("projects/{enc}/merge_requests/{number}/notes?per_page=100"),
        cwd,
        "Failed to load merge request notes",
    )
    .ok()
    .and_then(|v| v.as_array().cloned())
    .unwrap_or_default();
    Ok(normalize_detail(&mr, &notes, repo, project_id, project_title, cwd))
}

pub fn comment(repo: &str, number: i64, body: &str, cwd: &str) -> Result<Value, WsErr> {
    let (host, path) = split_repo(repo).ok_or_else(|| err("invalid GitLab repository encoding"))?;
    api_write(
        &host,
        "POST",
        &format!("projects/{}/merge_requests/{number}/notes", enc_path(&path)),
        &[("body", body)],
        cwd,
        "Failed to comment on merge request",
    )?;
    Ok(json!({"ok": true}))
}

pub fn merge(repo: &str, number: i64, squash: bool, cwd: &str) -> Result<Value, WsErr> {
    let (host, path) = split_repo(repo).ok_or_else(|| err("invalid GitLab repository encoding"))?;
    let fields: Vec<(&str, &str)> = if squash {
        vec![("squash", "true")]
    } else {
        vec![]
    };
    api_write(
        &host,
        "PUT",
        &format!("projects/{}/merge_requests/{number}/merge", enc_path(&path)),
        &fields,
        cwd,
        "Failed to merge",
    )?;
    Ok(json!({"ok": true}))
}

/// Diff of an MR via the changes endpoint — concatenated unified diffs per
/// file, matching what the shell renders through the same code path as gh.
pub fn diff(repo: &str, number: i64, cwd: &str) -> Result<Value, WsErr> {
    let (host, path) = split_repo(repo).ok_or_else(|| err("invalid GitLab repository encoding"))?;
    let v = api_get(
        &host,
        &format!(
            "projects/{}/merge_requests/{number}/diffs?per_page=100",
            enc_path(&path)
        ),
        cwd,
        "Failed to load merge request diff",
    )?;
    let mut text = String::new();
    let mut files = 0usize;
    for f in v.as_array().cloned().unwrap_or_default() {
        let new_path = str_at(&f, "new_path");
        files += 1;
        text.push_str(&format!("diff --git a/{new_path} b/{new_path}\n"));
        if let Some(d) = get(&f, "diff").as_str() {
            text.push_str(d);
            if !d.ends_with('\n') {
                text.push('\n');
            }
        }
    }
    let (patch, truncated) = if text.len() > 2_000_000 {
        (text[..2_000_000].to_string(), true)
    } else {
        (text, false)
    };
    let _ = files;
    Ok(json!({"patch": patch, "truncated": truncated}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_gitlab_encoding() {
        assert!(is_gitlab_repo("gitlab.com/group/repo"));
        assert!(is_gitlab_repo("gitlab.example.com/group/sub/repo"));
        assert!(!is_gitlab_repo("owner/repo"));
    }

    fn project(host: &str, path: &str) -> GitLabProjectRef {
        GitLabProjectRef {
            host: host.to_string(),
            path: path.to_string(),
        }
    }

    #[test]
    fn parses_remote_urls() {
        let accepted = [
            ("git@gitlab.com:acme/app.git", project("gitlab.com", "acme/app")),
            ("https://gitlab.com/acme/app.git", project("gitlab.com", "acme/app")),
            ("https://gitlab.com/acme/app", project("gitlab.com", "acme/app")),
            (
                "git@gitlab.example.com:group/sub/team/app.git",
                project("gitlab.example.com", "group/sub/team/app"),
            ),
            (
                "https://gitlab.example.com/group/sub/app.git/",
                project("gitlab.example.com", "group/sub/app"),
            ),
            (
                "ssh://git@gitlab.example.com:2222/group/sub/app.git",
                project("gitlab.example.com", "group/sub/app"),
            ),
            (
                "https://git.example.com:8443/group/app.git",
                project("git.example.com:8443", "group/app"),
            ),
            (
                "https://oauth2:secret-token@GitLab.Example.com/Group/App.git",
                project("gitlab.example.com", "Group/App"),
            ),
        ];
        for (url, expected) in accepted {
            assert_eq!(parse_gitlab_remote_url(url), Some(expected), "{url}");
        }

        for url in [
            "",
            "git@github.com:acme/app.git",
            "https://github.com/acme/app.git",
            "https://gitlab.com/app",
            "file:///srv/git/app.git",
            "/srv/git/app.git",
            "C:\\repos\\app",
            "git@local-alias:acme/app.git",
            "https://gitlab.com/acme/../app",
            "https://gitlab.com/acme/app?x=1",
        ] {
            assert_eq!(parse_gitlab_remote_url(url), None, "{url}");
        }
    }

    #[test]
    fn validates_gitlab_hosts_and_references_like_upstream() {
        assert!(is_likely_gitlab_host("gitlab.com"));
        assert!(is_likely_gitlab_host("gitlab.example.com:8443"));
        assert!(is_likely_gitlab_host("code.gitlab-ce.corp.net"));
        assert!(!is_likely_gitlab_host("git.example.com"));
        assert!(!is_likely_gitlab_host("bitbucket.org"));

        let nested = project("gitlab.example.com", "group/sub/app");
        let reference = gitlab_repository_reference(&nested);
        assert_eq!(reference, "gitlab.example.com/group/sub/app");
        assert_eq!(parse_gitlab_repository_reference(&reference), Some(nested));
        assert!(is_gitlab_repo("gitlab.com/acme/app"));
        assert!(is_gitlab_repo("git.example.com:8443/acme/app"));
        assert!(!is_gitlab_repo("acme/app"));
        assert!(!is_gitlab_repo("acme/app.js"));
        assert!(!is_gitlab_repo("github.com/acme/app"));
        assert!(!is_gitlab_repo("gitlab.com/app"));
    }

    #[test]
    fn resolves_first_gitlab_project_in_remote_preference_order() {
        let urls = [
            "git@github.com:owner/app.git",
            "https://git.example.com/group/custom.git",
            "git@gitlab.example.com:group/later.git",
        ];
        let mut probed = Vec::new();
        let resolved = resolve_gitlab_project_with(&urls, |host| {
            probed.push(host.to_string());
            host == "git.example.com"
        });
        assert_eq!(
            resolved,
            Some(GitLabProjectRef {
                host: "git.example.com".to_string(),
                path: "group/custom".to_string(),
            })
        );
        assert_eq!(probed, vec!["git.example.com"]);
    }

    #[test]
    fn likely_gitlab_hosts_do_not_need_an_auth_probe() {
        let urls = ["ssh://git@gitlab.example.com:2222/group/app.git"];
        let resolved = resolve_gitlab_project_with(&urls, |_| panic!("unexpected auth probe"));
        assert_eq!(
            resolved,
            Some(GitLabProjectRef {
                host: "gitlab.example.com".to_string(),
                path: "group/app".to_string(),
            })
        );
        assert!(resolve_gitlab_project_with(&["git@local-alias:group/app.git"], |_| true).is_none());
        assert!(resolve_gitlab_project_with(&["https://git.example.com/group/app.git"], |_| false).is_none());
    }

    #[test]
    fn normalizes_detail_shape() {
        let mr = json!({
            "iid": 7,
            "title": "Add feature",
            "description": "body text",
            "web_url": "https://gitlab.com/g/r/-/merge_requests/7",
            "author": {"username": "alice", "name": "Alice", "avatar_url": "https://x/a.png"},
            "state": "opened",
            "draft": false,
            "detailed_merge_status": "mergeable",
            "source_branch": "feat",
            "target_branch": "main",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-02T00:00:00Z",
            "merged_at": null,
            "closed_at": null,
            "labels": ["bug"],
            "reviewers": [{"username": "bob", "name": "Bob"}],
            "head_pipeline": {"status": "success", "web_url": "https://p"},
        });
        let notes = vec![json!({
            "author": {"username": "alice"}, "body": "note", "created_at": "2026-01-01T01:00:00Z", "system": false,
        })];
        let d = normalize_detail(&mr, &notes, "gitlab.com/g/r", "p1", "Proj", "/tmp");
        assert_eq!(d["number"], 7);
        assert_eq!(d["state"], "open");
        assert_eq!(d["mergeability"], "mergeable");
        assert_eq!(d["checks"][0]["conclusion"], "SUCCESS");
        assert_eq!(d["comments"].as_array().unwrap().len(), 1);
        assert_eq!(d["forge"], "gitlab");
    }

    #[test]
    fn system_notes_are_filtered() {
        let notes = vec![
            json!({"author": {}, "body": "real", "created_at": "1", "system": false}),
            json!({"author": {}, "body": "system-note", "created_at": "2", "system": true}),
        ];
        assert_eq!(normalize_notes(&notes).len(), 1);
    }
}
