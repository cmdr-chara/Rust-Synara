//! `githubInbox.*` native handlers: repository inbox list, issue detail and issue comment,
//! backed by the `gh` CLI. Repository inventory is resolved from the projection DB plus each
//! project's git remotes; pins come from `project_pull_request_pins`.

use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::process::Command;

use crate::orchestration_snapshot::{now_iso, open_state_copy, query_objects};
use crate::todo::WsErr;

const PAGE_SIZE: usize = 50;
const GITHUB_HOST: &str = "github.com";
const GITHUB_INBOX_SNAPSHOT_TTL_MS: u64 = 4 * 60_000;
const GITHUB_INBOX_SNAPSHOT_CAPACITY: usize = 512;
const GITHUB_INBOX_FORCE_REFRESH_COOLDOWN_MS: u64 = 10_000;
const GITHUB_INBOX_FAILURE_BACKOFF_BASE_MS: u64 = 30_000;
const GITHUB_INBOX_FAILURE_BACKOFF_MAX_MS: u64 = 10 * 60_000;
const GITHUB_INBOX_RATE_LIMIT_FALLBACK_PAUSE_MS: u64 = 60_000;
const GITHUB_INBOX_RATE_LIMIT_FLOOR: i64 = 200;
const GITHUB_INBOX_MAX_PROBE_EXTENSION_MS: u64 = 30 * 60_000;
const GITHUB_ITEM_DETAIL_CACHE_TTL_MS: u64 = 60_000;
const ISSUE_DETAIL_CACHE_MAX_ENTRIES: usize = 64;

fn err(msg: impl Into<String>) -> WsErr {
    WsErr(msg.into(), Some("GITHUB_INBOX"))
}

pub fn handle(tag: &str, payload: &Value) -> Result<Option<Value>, WsErr> {
    match tag {
        "githubInbox.list" => list(payload).map(Some),
        "githubInbox.issueDetail" => issue_detail(payload).map(Some),
        "githubInbox.issueComment" => issue_comment(payload).map(Some),
        _ => Ok(None),
    }
}

fn get<'a>(v: &'a Value, k: &str) -> &'a Value {
    v.get(k).unwrap_or(&Value::Null)
}

fn str_at<'a>(v: &'a Value, k: &str) -> &'a str {
    get(v, k).as_str().unwrap_or("")
}

fn opt_str(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        _ => None,
    }
}

fn non_negative(v: &Value) -> i64 {
    v.as_i64().filter(|n| *n >= 0).unwrap_or(0)
}

fn nodes(v: &Value, k: &str) -> Vec<Value> {
    get(v, k)
        .get("nodes")
        .and_then(|n| n.as_array())
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|n| !n.is_null())
        .collect()
}

// ---------------------------------------------------------------------------------------------
// gh process boundary
// ---------------------------------------------------------------------------------------------

pub(crate) struct GhOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub timed_out: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct GhRunOptions {
    pub(crate) timeout: std::time::Duration,
    pub(crate) allow_nonzero_exit: bool,
    pub(crate) max_buffer_bytes: usize,
    pub(crate) output_mode: crate::process_command::CliOutputMode,
}

impl Default for GhRunOptions {
    fn default() -> Self {
        Self {
            timeout: std::time::Duration::from_secs(30),
            allow_nonzero_exit: false,
            max_buffer_bytes: 8 * 1024 * 1024,
            output_mode: crate::process_command::CliOutputMode::Error,
        }
    }
}

pub(crate) fn gh_run(args: &[String], cwd: &str) -> Result<GhOutput, String> {
    gh_run_with_options(args, cwd, GhRunOptions::default())
}

/// Opt-in escape hatch for upstream `allowNonZeroExit` flows such as async
/// merge probes and duplicate-create recovery. Ordinary callers must use
/// `gh_run`, which treats a nonzero exit as the normalized command error.
pub(crate) fn gh_run_allow_nonzero(args: &[String], cwd: &str) -> Result<GhOutput, String> {
    gh_run_with_options(
        args,
        cwd,
        GhRunOptions {
            allow_nonzero_exit: true,
            ..GhRunOptions::default()
        },
    )
}

fn github_cli_error_message(detail: String) -> String {
    format!("GitHub CLI failed in execute: {detail}")
}

pub(crate) fn normalize_gh_spawn_error(args: &[String], error: &str) -> String {
    if error == "program not found" || error.contains("No such file or directory") {
        return github_cli_error_message(
            "GitHub CLI (`gh`) is required but not available on PATH.".to_string(),
        );
    }
    github_cli_error_message(format!(
        "GitHub CLI command failed: Failed to run gh {}: {}",
        args.join(" "),
        error
    ))
}

fn normalize_gh_process_error(process_error: String) -> String {
    let lower = process_error.to_lowercase();
    if lower.contains("authentication failed")
        || lower.contains("not logged in")
        || lower.contains("gh auth login")
        || lower.contains("no oauth token")
        || lower.contains("bad credentials")
        || lower.contains("http 401")
        || lower.contains("401 unauthorized")
    {
        return github_cli_error_message(
            "GitHub CLI is not authenticated. Run `gh auth login` and retry.".to_string(),
        );
    }
    if is_github_rate_limit_message(&process_error) {
        return github_cli_error_message(GITHUB_RATE_LIMIT_MESSAGE.to_string());
    }
    if lower.contains("could not resolve to a pullrequest")
        || lower.contains("repository.pullrequest")
        || lower.contains("no pull requests found for branch")
        || lower.contains("pull request not found")
    {
        return github_cli_error_message(
            "Pull request not found. Check the PR number or URL and try again.".to_string(),
        );
    }
    github_cli_error_message(format!("GitHub CLI command failed: {process_error}"))
}

pub(crate) fn normalize_gh_timeout_error(args: &[String]) -> String {
    normalize_gh_timeout_output_error(args, "")
}

pub(crate) fn normalize_gh_timeout_output_error(args: &[String], stderr: &str) -> String {
    let stderr = stderr.trim();
    let detail = if stderr.is_empty() {
        String::new()
    } else {
        format!(" {stderr}")
    };
    normalize_gh_process_error(format!("gh {} timed out.{}", args.join(" "), detail))
}

/// Port of `normalizeExitError` followed by `normalizeGitHubCliError` for a
/// nonzero gh exit. `stdout` is intentionally not part of the process error,
/// matching upstream.
pub(crate) fn normalize_gh_exit_error(args: &[String], output: &GhOutput) -> String {
    let stderr = output.stderr.trim();
    let detail = if stderr.is_empty() {
        String::new()
    } else {
        format!(" {stderr}")
    };
    normalize_gh_process_error(format!(
        "gh {} failed (code={}, signal=null).{}",
        args.join(" "),
        output.code,
        detail
    ))
}

pub(crate) fn gh_run_with_timeout(
    args: &[String],
    cwd: &str,
    timeout: std::time::Duration,
) -> Result<GhOutput, String> {
    gh_run_with_options(
        args,
        cwd,
        GhRunOptions {
            timeout,
            ..GhRunOptions::default()
        },
    )
}

fn normalize_gh_command_error(
    args: &[String],
    error: &crate::process_command::CliCommandError,
) -> String {
    match error {
        crate::process_command::CliCommandError::Spawn(message) => {
            normalize_gh_spawn_error(args, message)
        }
        crate::process_command::CliCommandError::Run(message)
        | crate::process_command::CliCommandError::Internal(message) => github_cli_error_message(
            format!("GitHub CLI command failed: {message}"),
        ),
    }
}

pub(crate) fn gh_run_with_options(
    args: &[String],
    cwd: &str,
    options: GhRunOptions,
) -> Result<GhOutput, String> {
    gh_run_inner(args, cwd, None, options, None)
}

pub(crate) fn gh_run_cancelable(
    args: &[String],
    cwd: &str,
    cancellation: crate::process_command::CliCancellationToken,
) -> Result<GhOutput, String> {
    gh_run_inner(
        args,
        cwd,
        None,
        GhRunOptions::default(),
        Some(cancellation),
    )
}

pub(crate) fn gh_stdin(args: &[String], stdin: &str, cwd: &str) -> Result<GhOutput, String> {
    gh_stdin_with_options(args, stdin, cwd, GhRunOptions::default())
}

pub(crate) fn gh_stdin_with_options(
    args: &[String],
    stdin: &str,
    cwd: &str,
    options: GhRunOptions,
) -> Result<GhOutput, String> {
    gh_run_inner(args, cwd, Some(stdin.to_string()), options, None)
}

fn gh_run_inner(
    args: &[String],
    cwd: &str,
    stdin: Option<String>,
    options: GhRunOptions,
    cancellation: Option<crate::process_command::CliCancellationToken>,
) -> Result<GhOutput, String> {
    let mut command = Command::new("gh");
    command
        .args(args)
        .current_dir(if cwd.is_empty() { "." } else { cwd })
        .env("GH_HOST", GITHUB_HOST)
        .stdin(if stdin.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let out = crate::process_command::run_command_capture_with_timeout_output_and_cancellation(
        command,
        options.timeout,
        stdin,
        crate::process_command::CliCommandOptions {
            max_buffer_bytes: options.max_buffer_bytes,
            output_mode: options.output_mode,
        },
        None,
        cancellation,
    )
    .map_err(|error| normalize_gh_command_error(args, &error))?;
    let output = GhOutput {
        code: out.code,
        stdout: out.stdout,
        stderr: out.stderr,
        stdout_truncated: out.stdout_truncated,
        stderr_truncated: out.stderr_truncated,
        timed_out: out.timed_out,
    };
    if out.timed_out && !options.allow_nonzero_exit {
        note_github_command_failure(&output.stderr);
        return Err(normalize_gh_timeout_output_error(args, &output.stderr));
    }
    if output.code != 0 && !options.allow_nonzero_exit {
        note_github_command_failure(&output.stderr);
        return Err(normalize_gh_exit_error(args, &output));
    }
    Ok(output)
}

/// Port of `summarizeGitHubInboxError`: first meaningful line of the failure, `gh:` stripped.
pub(crate) fn summarize_error(stderr: &str) -> String {
    let text = stderr.trim().trim_start_matches("gh:").trim();
    for line in text.lines() {
        let l = line.trim();
        if !l.is_empty() {
            return if l.chars().count() > 300 {
                format!("{}...", l.chars().take(297).collect::<String>())
            } else {
                l.to_string()
            };
        }
    }
    "GitHub request failed.".to_string()
}

fn summarize_inbox_error(message: &str) -> String {
    if rate_limited(message) {
        return "GitHub rate limit reached.".to_string();
    }
    if is_global_github_cli_error_message(message) {
        return message
            .strip_prefix("GitHub CLI failed in execute: ")
            .unwrap_or(message)
            .to_string();
    }
    let mut text = message.trim();
    if let Some(position) = text.find("failed (code=") {
        if let Some(end) = text[position..].find(").") {
            text = text[position + end + 2..].trim();
        }
    } else if let Some(position) = text.find("timed out.") {
        text = text[position + "timed out.".len()..].trim();
    }
    text = text.trim_start_matches("gh:").trim();
    summarize_error(text)
}

pub(crate) fn gh_json(args: &[String], cwd: &str) -> Result<Value, String> {
    let out = gh_run(args, cwd)?;
    serde_json::from_str(&out.stdout).map_err(|e| format!("gh returned invalid JSON ({e})"))
}

const GITHUB_READ_SLOTS: usize = 6;
const GITHUB_RATE_LIMIT_FALLBACK_PAUSE: std::time::Duration =
    std::time::Duration::from_millis(60_000);
const GITHUB_RATE_LIMIT_MESSAGE: &str =
    "GitHub rate limit reached. Synara will retry after the limit resets.";

#[derive(Default)]
struct GitHubReadGateState {
    in_use: usize,
    paused_until: Option<std::time::Instant>,
}

/// One bounded queue and one rate-limit pause shared by every background `gh`
/// read, ported from upstream `makeGitHubReadGate`. Mutations never enter the
/// queue. It is a value, not a process global, so tests can drive an isolated
/// instance instead of sharing the live one.
struct GitHubReadGate {
    state: std::sync::Mutex<GitHubReadGateState>,
    condvar: std::sync::Condvar,
}

impl GitHubReadGate {
    fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(GitHubReadGateState::default()),
            condvar: std::sync::Condvar::new(),
        }
    }

    fn paused(&self, state: &GitHubReadGateState) -> bool {
        state
            .paused_until
            .is_some_and(|paused_until| paused_until > std::time::Instant::now())
    }

    /// Starts the pause when `error` is a rate-limit failure. Every queued
    /// reader is woken so the limit fails fast: upstream's semaphore hands a
    /// permit to each queued read in turn, so a pause with more waiters than
    /// slots still refuses all of them instead of leaving the tail asleep.
    fn note_failure(&self, error: &str) {
        let detail = github_cli_error_detail(error);
        if detail != GITHUB_RATE_LIMIT_MESSAGE && !is_github_rate_limit_message(detail) {
            return;
        }
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let until = std::time::Instant::now() + GITHUB_RATE_LIMIT_FALLBACK_PAUSE;
        state.paused_until = Some(state.paused_until.map_or(until, |current| current.max(until)));
        self.condvar.notify_all();
    }

    fn with_read<T>(&self, operation: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "GitHub read gate lock failed".to_string())?;
        loop {
            // Checked before and again once a slot frees: a read queued before
            // the limit hit must not run when a permit becomes available.
            if self.paused(&state) {
                return Err(format!(
                    "GitHub CLI failed in withRead: {GITHUB_RATE_LIMIT_MESSAGE}"
                ));
            }
            if state.in_use < GITHUB_READ_SLOTS {
                state.in_use += 1;
                break;
            }
            state = self
                .condvar
                .wait(state)
                .map_err(|_| "GitHub read gate lock failed".to_string())?;
        }
        drop(state);

        let _slot = GitHubReadSlot { gate: self };
        let result = operation();
        if let Err(error) = &result {
            self.note_failure(error);
        }
        result
    }
}

static GITHUB_READ_GATE: std::sync::LazyLock<GitHubReadGate> =
    std::sync::LazyLock::new(GitHubReadGate::new);

struct GitHubReadSlot<'a> {
    gate: &'a GitHubReadGate,
}

impl Drop for GitHubReadSlot<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.gate.state.lock() {
            state.in_use = state.in_use.saturating_sub(1);
            self.gate.condvar.notify_one();
        }
    }
}

pub(crate) fn is_github_rate_limit_message(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("api rate limit")
        || lower.contains("secondary rate limit")
        || lower.contains("rate limit exceeded")
        || lower.contains("rate limit already exceeded")
        || lower.contains("http 429")
        || (lower.contains("http 403") && lower.contains("rate limit"))
}

pub(crate) fn github_cli_error_detail(error: &str) -> &str {
    error
        .strip_prefix("GitHub CLI failed in execute: ")
        .or_else(|| error.strip_prefix("GitHub CLI failed in withRead: "))
        .unwrap_or(error)
}

/// Nonzero gh mutations do not go through a read wrapper, but upstream still
/// reports their rate-limit failures to the shared read gate.
pub(crate) fn note_github_command_failure(stderr: &str) {
    if is_github_rate_limit_message(stderr) {
        GITHUB_READ_GATE.note_failure(stderr);
    }
}

pub(crate) fn with_github_read<T>(
    operation: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    GITHUB_READ_GATE.with_read(operation)
}

pub(crate) fn graphql_host(
    host: &str,
    query: &str,
    vars: &[String],
    cwd: &str,
) -> Result<Value, String> {
    let mut args: Vec<String> = vec![
        "api".into(),
        "graphql".into(),
        "--hostname".into(),
        host.into(),
        "-f".into(),
        format!("query={query}"),
    ];
    args.extend(vars.iter().cloned());
    gh_json(&args, cwd)
}

fn graphql(query: &str, vars: &[String], cwd: &str) -> Result<Value, String> {
    let build = |q: &str| {
        let mut args: Vec<String> = vec![
            "api".into(),
            "graphql".into(),
            "--hostname".into(),
            GITHUB_HOST.into(),
            "-f".into(),
            format!("query={q}"),
        ];
        args.extend(vars.iter().cloned());
        args
    };
    match gh_json(&build(query), cwd) {
        Ok(v) => Ok(v),
        Err(e) => {
            // Tokens without read:org cannot select Team.slug; retry once with the
            // team fragment stripped so review listing still works (team review
            // requests are simply absent for those tokens).
            if (e.contains("INSUFFICIENT_SCOPES") || e.contains("read:org"))
                && query.contains("... on Team { slug }")
            {
                let stripped = query.replace("... on Team { slug }", "");
                gh_json(&build(&stripped), cwd)
            } else {
                Err(e)
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// GraphQL documents (same selections as the upstream inbox read)
// ---------------------------------------------------------------------------------------------

fn inbox_fragments() -> String {
    "fragment InboxActorFields on Actor { __typename login avatarUrl url ... on User { name } }\n\
     fragment InboxPullRequestFields on PullRequest {\n  __typename number title url state isDraft additions deletions createdAt updatedAt closedAt mergedAt\n  \
     headRefName baseRefName reviewDecision mergeable\n  author { ...InboxActorFields }\n  \
     reviewRequests(first: 20) { nodes { requestedReviewer { __typename ... on User { login } ... on Team { slug } } } }\n  \
     labels(first: 20) { nodes { name color } }\n  assignees(first: 10) { nodes { login avatarUrl url name } }\n  \
     comments { totalCount }\n  stackEntry { position }\n  stack { number size baseRefName }\n}\n\
     fragment InboxIssueFields on Issue {\n  __typename number title url state stateReason createdAt updatedAt closedAt\n  \
     author { ...InboxActorFields }\n  labels(first: 20) { nodes { name color } }\n  \
     assignees(first: 10) { nodes { login avatarUrl url name } }\n  comments { totalCount }\n}"
        .to_string()
}

fn inbox_query(sort: &str) -> String {
    let order = if sort == "created" {
        "CREATED_AT"
    } else {
        "UPDATED_AT"
    };
    format!(
        "query($owner: String!, $name: String!, $prStates: [PullRequestState!], $issueStates: [IssueState!], $reviewQuery: String!, $includeReview: Boolean!) {{\n  \
         viewer {{ login }}\n  rateLimit {{ cost remaining resetAt }}\n  \
         repository(owner: $owner, name: $name) {{\n    \
         pullRequests(states: $prStates, first: {PAGE_SIZE}, orderBy: {{field: {order}, direction: DESC}}) {{ totalCount nodes {{ ...InboxPullRequestFields }} }}\n    \
         issues(states: $issueStates, first: {PAGE_SIZE}, orderBy: {{field: {order}, direction: DESC}}) {{ totalCount nodes {{ ...InboxIssueFields }} }}\n  }}\n  \
         reviewRequested: search(query: $reviewQuery, type: ISSUE, first: {PAGE_SIZE}) @include(if: $includeReview) {{ issueCount nodes {{ ... on PullRequest {{ number }} }} }}\n}}\n{}",
        inbox_fragments()
    )
}

fn involvement_query() -> String {
    format!(
        "query($mineQuery: String!) {{\n  rateLimit {{ cost remaining resetAt }}\n  \
         mine: search(query: $mineQuery, type: ISSUE, first: {PAGE_SIZE}) {{\n    \
         issueCount nodes {{ __typename ...InboxPullRequestFields ...InboxIssueFields }}\n  }}\n}}\n{}",
        inbox_fragments()
    )
}

fn inbox_vars(repo: &str, state: &str) -> Vec<String> {
    let (owner, name) = repo.split_once('/').unwrap_or(("", ""));
    let mut v = vec![
        "-f".into(),
        format!("owner={owner}"),
        "-f".into(),
        format!("name={name}"),
    ];
    if state == "open" {
        v.push("-f".into());
        v.push("prStates[]=OPEN".into());
        v.push("-f".into());
        v.push("issueStates[]=OPEN".into());
    } else {
        for s in ["CLOSED", "MERGED"] {
            v.push("-f".into());
            v.push(format!("prStates[]={s}"));
        }
        v.push("-f".into());
        v.push("issueStates[]=CLOSED".into());
    }
    v.push("-f".into());
    v.push(format!(
        "reviewQuery=repo:{repo} is:pr is:open review-requested:@me"
    ));
    v.push("-F".into());
    v.push(format!("includeReview={}", state == "open"));
    v
}

// ---------------------------------------------------------------------------------------------
// Project inventory + pins
// ---------------------------------------------------------------------------------------------

#[derive(Clone)]
struct Project {
    id: String,
    title: String,
    workspace_root: String,
}

#[derive(Clone)]
struct ProjectPin {
    project_id: String,
    repository_key: String,
    number: i64,
}

fn live_projects() -> Vec<Project> {
    let Some(copy) = open_state_copy() else {
        return Vec::new();
    };
    query_objects(
        &copy.conn,
        "SELECT project_id, title, workspace_root, kind, deleted_at FROM projection_projects \
         ORDER BY created_at, project_id",
        &[],
        &[],
        &[],
    )
    .into_iter()
    .filter(|p| get(p, "deletedAt").is_null() && str_at(p, "kind") == "project")
    .map(|p| Project {
        id: str_at(&p, "projectId").to_string(),
        title: str_at(&p, "title").to_string(),
        workspace_root: str_at(&p, "workspaceRoot").to_string(),
    })
    .filter(|p| !p.id.is_empty() && !p.workspace_root.is_empty())
    .collect()
}

fn pin_rows() -> Vec<ProjectPin> {
    let Some(copy) = open_state_copy() else {
        return Vec::new();
    };
    let Ok(mut stmt) = copy.conn.prepare(
        "SELECT project_id, repository_key, pull_request_number FROM project_pull_request_pins \
         ORDER BY project_id ASC, repository_key ASC, pull_request_number ASC",
    ) else {
        return Vec::new();
    };
    stmt.query_map([], |r| {
        Ok(ProjectPin {
            project_id: r.get::<_, String>(0)?,
            repository_key: r.get::<_, String>(1)?,
            number: r.get::<_, i64>(2)?,
        })
    })
    .map(|rows| rows.flatten().collect())
    .unwrap_or_default()
}

fn pins_from_rows(rows: &[ProjectPin]) -> HashSet<(String, String, i64)> {
    rows.iter()
        .map(|pin| {
            (
                pin.project_id.clone(),
                pin.repository_key.to_lowercase(),
                pin.number,
            )
        })
        .collect()
}

fn set_pin_stored(
    project_id: &str,
    repository_key: &str,
    number: i64,
    is_pinned: bool,
) -> Result<(), String> {
    let conn = crate::orchestration_engine::open_state_rw().map_err(|error| error.0)?;
    let key = repository_key.trim().to_lowercase();
    if is_pinned {
        conn.execute(
            "INSERT INTO project_pull_request_pins \
             (project_id, repository_key, pull_request_number) VALUES (?1, ?2, ?3) \
             ON CONFLICT DO NOTHING",
            rusqlite::params![project_id, key, number],
        )
        .map_err(|error| error.to_string())?;
    } else {
        conn.execute(
            "DELETE FROM project_pull_request_pins \
             WHERE project_id = ?1 AND repository_key = ?2 AND pull_request_number = ?3",
            rusqlite::params![project_id, key, number],
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn project_by_id(id: &str) -> Option<Project> {
    live_projects().into_iter().find(|p| p.id == id)
}

fn validate_project_repository(project: &Project, input: &str) -> Result<String, WsErr> {
    if let Some(reference) = crate::gitlab_mrs::parse_gitlab_repository_reference(input.trim()) {
        let repository = crate::gitlab_mrs::gitlab_repository_reference(&reference);
        if let Some(resolved) = resolve_gitlab_project_cached(project) {
            let resolved_repository = crate::gitlab_mrs::gitlab_repository_reference(&resolved);
            if resolved_repository.eq_ignore_ascii_case(&repository) {
                return Ok(resolved_repository);
            }
        }
        return Err(err("GitLab project does not belong to the selected project."));
    }
    let repository = crate::pull_requests::validate_repository(input)?;
    let inventory = crate::pull_requests::resolve_repositories_cached(&project.workspace_root)?;
    inventory
        .into_iter()
        .find(|candidate| candidate.eq_ignore_ascii_case(&repository))
        .ok_or_else(|| err("GitHub repository does not belong to the selected project."))
}

// ---------------------------------------------------------------------------------------------
// Node normalization
// ---------------------------------------------------------------------------------------------

fn actor(node: &Value) -> Value {
    let login = match opt_str(get(node, "login")) {
        Some(l) => l,
        None => return Value::Null,
    };
    json!({
        "login": login,
        "name": opt_str(get(node, "name")),
        "avatarUrl": opt_str(get(node, "avatarUrl")),
        "url": opt_str(get(node, "url")),
    })
}

fn inbox_actors(node: &Value, k: &str) -> Vec<Value> {
    nodes(node, k)
        .into_iter()
        .map(|a| actor(&a))
        .filter(|a| !a.is_null())
        .collect()
}

fn labels(node: &Value) -> Vec<Value> {
    nodes(node, "labels")
        .into_iter()
        .filter_map(|l| {
            opt_str(get(&l, "name"))
                .map(|name| json!({"name": name, "color": opt_str(get(&l, "color"))}))
        })
        .collect()
}

fn pr_state(node: &Value) -> &'static str {
    if opt_str(get(node, "mergedAt")).is_some() || get(node, "state").as_str() == Some("MERGED") {
        "merged"
    } else if get(node, "state").as_str() == Some("CLOSED") {
        "closed"
    } else {
        "open"
    }
}

fn issue_state(node: &Value) -> &'static str {
    if get(node, "state").as_str() == Some("CLOSED") {
        "closed"
    } else {
        "open"
    }
}

fn issue_state_reason(node: &Value, state: &str) -> Value {
    if state == "open" {
        return Value::Null;
    }
    match get(node, "stateReason").as_str() {
        Some("COMPLETED") => json!("completed"),
        Some("NOT_PLANNED") => json!("not-planned"),
        Some("DUPLICATE") => json!("duplicate"),
        _ => Value::Null,
    }
}

fn mergeability(node: &Value) -> &'static str {
    match get(node, "mergeable").as_str() {
        Some("MERGEABLE") => "mergeable",
        Some("CONFLICTING") => "conflicting",
        _ => "unknown",
    }
}

fn review_request_logins(node: &Value) -> Vec<String> {
    nodes(node, "reviewRequests")
        .into_iter()
        .filter(|r| {
            get(r, "requestedReviewer")
                .get("__typename")
                .and_then(Value::as_str)
                != Some("Team")
        })
        .filter_map(|r| {
            get(&r, "requestedReviewer")
                .get("login")
                .and_then(|l| opt_str(l))
        })
        .collect()
}

fn stack_of(node: &Value) -> Value {
    let stack = get(node, "stack");
    let entry = get(node, "stackEntry");
    if stack.is_null() || entry.is_null() {
        return Value::Null;
    }
    let (size, position) = (
        non_negative(get(stack, "size")),
        non_negative(get(entry, "position")),
    );
    if position == 0 || position > size {
        return Value::Null;
    }
    json!({
        "number": non_negative(get(stack, "number")),
        "size": size,
        "position": position,
        "baseBranch": str_at(stack, "baseRefName"),
    })
}

fn inbox_pr(node: &Value) -> Value {
    json!({
        "number": non_negative(get(node, "number")),
        "title": str_at(node, "title"),
        "url": str_at(node, "url"),
        "author": actor(get(node, "author")),
        "headBranch": str_at(node, "headRefName"),
        "baseBranch": str_at(node, "baseRefName"),
        "state": pr_state(node),
        "isDraft": get(node, "isDraft").as_bool().unwrap_or(false),
        "additions": non_negative(get(node, "additions")),
        "deletions": non_negative(get(node, "deletions")),
        "createdAt": str_at(node, "createdAt"),
        "updatedAt": str_at(node, "updatedAt"),
        "reviewDecision": opt_str(get(node, "reviewDecision")),
        "labels": labels(node),
        "mergeability": mergeability(node),
        "stack": stack_of(node),
        "commentCount": non_negative(get(get(node, "comments"), "totalCount")),
        "assignees": inbox_actors(node, "assignees"),
    })
}

fn inbox_issue(node: &Value) -> Value {
    let state = issue_state(node);
    json!({
        "number": non_negative(get(node, "number")),
        "title": str_at(node, "title"),
        "url": str_at(node, "url"),
        "author": actor(get(node, "author")),
        "state": state,
        "stateReason": issue_state_reason(node, state),
        "labels": labels(node),
        "assignees": inbox_actors(node, "assignees"),
        "commentCount": non_negative(get(get(node, "comments"), "totalCount")),
        "createdAt": str_at(node, "createdAt"),
        "updatedAt": str_at(node, "updatedAt"),
        "closedAt": opt_str(get(node, "closedAt")),
    })
}

fn involvement(author: &Value, assignees: &[Value], viewer: &str, matched: bool) -> Value {
    let v = viewer.trim().to_lowercase();
    let same = |a: &Value| !v.is_empty() && str_at(a, "login").to_lowercase() == v;
    let authored = !author.is_null() && same(author);
    let assigned = assignees.iter().any(same);
    json!({
        "authored": authored,
        "assigned": assigned,
        "involved": authored || assigned || matched,
    })
}

fn viewer_review_requested(
    author: &Value,
    logins: &[String],
    viewer: &str,
    matched_search: bool,
) -> bool {
    let v = viewer.trim().to_lowercase();
    let distinct = author.is_null() || str_at(author, "login").to_lowercase() != v;
    distinct && (matched_search || logins.iter().any(|l| l.trim().to_lowercase() == v))
}

fn localeish_compare(left: &str, right: &str) -> std::cmp::Ordering {
    // Close ASCII/Unicode-default approximation of JavaScript's default
    // `localeCompare`: case-insensitive first, lowercase before uppercase on ties.
    left.to_lowercase()
        .cmp(&right.to_lowercase())
        .then_with(|| right.cmp(left))
}

fn ordered_projects<'a>(projects: &[&'a Project]) -> Vec<&'a Project> {
    let mut ordered = projects.to_vec();
    ordered.sort_by(|left, right| {
        localeish_compare(&left.title, &right.title).then_with(|| left.id.cmp(&right.id))
    });
    ordered
}

fn preferred_project<'a>(ordered: &[&'a Project], head_branch: &str) -> &'a Project {
    let branch = head_branch.trim().to_lowercase();
    if !branch.is_empty() {
        if let Some(project) = ordered
            .iter()
            .find(|project| project.title.trim().to_lowercase() == branch)
        {
            return *project;
        }
    }
    ordered[0]
}

fn contexts(
    projects: &[&Project],
    repo: &str,
    number: i64,
    pins: &HashSet<(String, String, i64)>,
) -> Vec<Value> {
    projects
        .iter()
        .map(|p| {
            json!({
                "projectId": p.id,
                "projectTitle": p.title,
                "isPinned": pins.contains(&(p.id.clone(), repo.to_lowercase(), number)),
            })
        })
        .collect()
}

fn pr_entry(
    node: &Value,
    repo: &str,
    projects: &[&Project],
    viewer: &str,
    review_requested: &HashSet<i64>,
    involved: &HashSet<i64>,
    pins: &HashSet<(String, String, i64)>,
) -> Value {
    let pr = inbox_pr(node);
    let number = non_negative(get(&pr, "number"));
    let ordered = ordered_projects(projects);
    let ctxs = contexts(&ordered, repo, number, pins);
    let first = preferred_project(&ordered, str_at(&pr, "headBranch"));
    let assignees: Vec<Value> = get(&pr, "assignees")
        .as_array()
        .cloned()
        .unwrap_or_default();
    json!({
        "kind": "pullRequest",
        "projectId": first.id,
        "projectTitle": first.title,
        "projectContexts": ctxs,
        "repository": repo,
        "number": number,
        "title": get(&pr, "title"),
        "url": get(&pr, "url"),
        "author": get(&pr, "author"),
        "headBranch": get(&pr, "headBranch"),
        "baseBranch": get(&pr, "baseBranch"),
        "state": get(&pr, "state"),
        "isDraft": get(&pr, "isDraft"),
        "additions": get(&pr, "additions"),
        "deletions": get(&pr, "deletions"),
        "createdAt": get(&pr, "createdAt"),
        "updatedAt": get(&pr, "updatedAt"),
        "reviewDecision": get(&pr, "reviewDecision"),
        "viewerReviewRequested": viewer_review_requested(
            get(&pr, "author"),
            &review_request_logins(node),
            viewer,
            review_requested.contains(&number),
        ),
        "isPinned": ctxs.iter().any(|c| get(c, "isPinned").as_bool().unwrap_or(false)),
        "mergeability": get(&pr, "mergeability"),
        "stack": get(&pr, "stack"),
        "labels": get(&pr, "labels"),
        "commentCount": get(&pr, "commentCount"),
        "assignees": get(&pr, "assignees"),
        "viewerInvolvement": involvement(get(&pr, "author"), &assignees, viewer, involved.contains(&number)),
    })
}

fn issue_entry(
    node: &Value,
    repo: &str,
    projects: &[&Project],
    viewer: &str,
    involved: &HashSet<i64>,
    pins: &HashSet<(String, String, i64)>,
) -> Value {
    let issue = inbox_issue(node);
    let number = non_negative(get(&issue, "number"));
    let ordered = ordered_projects(projects);
    let ctxs = contexts(&ordered, repo, number, pins);
    let first = preferred_project(&ordered, "");
    let assignees: Vec<Value> = get(&issue, "assignees")
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut e = Map::new();
    e.insert("kind".into(), json!("issue"));
    e.insert("projectId".into(), json!(first.id));
    e.insert("projectTitle".into(), json!(first.title));
    e.insert("projectContexts".into(), Value::Array(ctxs.clone()));
    e.insert("repository".into(), json!(repo));
    for k in [
        "number",
        "title",
        "url",
        "author",
        "state",
        "stateReason",
        "labels",
        "assignees",
        "commentCount",
        "createdAt",
        "updatedAt",
        "closedAt",
    ] {
        e.insert(k.to_string(), get(&issue, k).clone());
    }
    e.insert(
        "isPinned".into(),
        json!(
            ctxs.iter()
                .any(|c| get(c, "isPinned").as_bool().unwrap_or(false))
        ),
    );
    e.insert(
        "viewerInvolvement".into(),
        involvement(
            get(&issue, "author"),
            &assignees,
            viewer,
            involved.contains(&number),
        ),
    );
    Value::Object(e)
}

fn gitlab_issue_entry(issue: &Value, repo: &str, projects: &[&Project]) -> Value {
    let number = non_negative(get(issue, "number"));
    // Upstream pins are GitHub-only; GitLab rows never carry them.
    let no_pins = HashSet::new();
    let ordered = ordered_projects(projects);
    let ctxs = contexts(&ordered, repo, number, &no_pins);
    let first = preferred_project(&ordered, "");
    let mut entry = Map::new();
    entry.insert("kind".into(), json!("issue"));
    entry.insert("projectId".into(), json!(first.id));
    entry.insert("projectTitle".into(), json!(first.title));
    entry.insert("projectContexts".into(), Value::Array(ctxs));
    entry.insert("repository".into(), json!(repo));
    for key in [
        "number",
        "title",
        "url",
        "author",
        "state",
        "labels",
        "assignees",
        "commentCount",
        "createdAt",
        "updatedAt",
        "closedAt",
    ] {
        entry.insert(key.to_string(), get(issue, key).clone());
    }
    entry.insert("stateReason".into(), Value::Null);
    entry.insert("isPinned".into(), json!(false));
    entry.insert(
        "viewerInvolvement".into(),
        json!({"authored": false, "assigned": false, "involved": false}),
    );
    Value::Object(entry)
}

fn inbox_snapshot_key(repository: &str, state: &str, sort: &str) -> String {
    format!("{}\0{}\0{}", repository.trim().to_lowercase(), state, sort)
}

#[derive(Clone)]
struct InboxError {
    message: String,
    reason: &'static str,
}

#[derive(Clone)]
struct InboxEntry {
    response: Value,
    etag: Option<String>,
    fetched_at_ms: u64,
    validated_at_ms: u64,
    involvement_error: Option<InboxError>,
}

#[derive(Clone)]
struct InboxFailure {
    count: u32,
    retry_at_ms: u64,
    error: InboxError,
}

struct InboxLoad {
    entry: Option<InboxEntry>,
    error: Option<InboxError>,
    retry_at_ms: Option<u64>,
}

fn cache_value_from_inbox_entry(entry: &InboxEntry) -> Value {
    json!({
        "response": entry.response,
        "etag": entry.etag.clone(),
        "fetchedAtMs": entry.fetched_at_ms,
        "validatedAtMs": entry.validated_at_ms,
        "involvementError": entry.involvement_error.as_ref().map(|error| json!({
            "message": error.message,
            "reason": error.reason,
        })),
    })
}

fn inbox_entry_from_cache_value(value: Value) -> InboxEntry {
    let involvement_error = value
        .get("involvementError")
        .filter(|error| !error.is_null())
        .map(|error| InboxError {
            message: str_at(error, "message").to_string(),
            reason: if str_at(error, "reason") == "rate-limited" {
                "rate-limited"
            } else {
                "unavailable"
            },
        });
    InboxEntry {
        response: value.get("response").cloned().unwrap_or(Value::Null),
        etag: value.get("etag").and_then(Value::as_str).map(str::to_string),
        fetched_at_ms: value.get("fetchedAtMs").and_then(Value::as_u64).unwrap_or(0),
        validated_at_ms: value.get("validatedAtMs").and_then(Value::as_u64).unwrap_or(0),
        involvement_error,
    }
}

struct InboxSnapshotState {
    entries: HashMap<String, InboxEntry>,
    order: VecDeque<String>,
    generations: HashMap<String, u64>,
    full_read_required: HashSet<String>,
    failures: HashMap<String, InboxFailure>,
    latest_rate_limit: Option<(i64, u64)>,
    paused_until_ms: u64,
}

impl Default for InboxSnapshotState {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            generations: HashMap::new(),
            full_read_required: HashSet::new(),
            failures: HashMap::new(),
            latest_rate_limit: None,
            paused_until_ms: 0,
        }
    }
}

static INBOX_SNAPSHOT_STATE: std::sync::LazyLock<std::sync::Mutex<InboxSnapshotState>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(InboxSnapshotState::default()));
static INBOX_SNAPSHOT_IN_FLIGHT: std::sync::LazyLock<crate::pull_requests::KeyedSingleFlightCache> =
    std::sync::LazyLock::new(|| {
        crate::pull_requests::KeyedSingleFlightCache::new(
            std::time::Duration::ZERO,
            GITHUB_INBOX_SNAPSHOT_CAPACITY,
        )
    });
static PIN_RECOVERY_CACHE: std::sync::LazyLock<crate::pull_requests::KeyedSingleFlightCache> =
    std::sync::LazyLock::new(|| {
        crate::pull_requests::KeyedSingleFlightCache::new(
            std::time::Duration::from_millis(GITHUB_INBOX_SNAPSHOT_TTL_MS),
            64,
        )
    });
static ISSUE_DETAIL_CACHE: std::sync::LazyLock<crate::pull_requests::KeyedSingleFlightCache> =
    std::sync::LazyLock::new(|| {
        crate::pull_requests::KeyedSingleFlightCache::new(
            std::time::Duration::from_millis(GITHUB_ITEM_DETAIL_CACHE_TTL_MS),
            ISSUE_DETAIL_CACHE_MAX_ENTRIES,
        )
    });

fn unix_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn iso_from_unix_ms(ms: u64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms as i64)
        .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(now_iso)
}

fn parse_iso_unix_ms(text: &str) -> Option<u64> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .and_then(|time| u64::try_from(time.timestamp_millis()).ok())
}

fn github_inbox_failure_backoff_ms(consecutive_failures: u32) -> u64 {
    let exponent = consecutive_failures.saturating_sub(1).min(16);
    GITHUB_INBOX_FAILURE_BACKOFF_BASE_MS
        .saturating_mul(1u64 << exponent)
        .min(GITHUB_INBOX_FAILURE_BACKOFF_MAX_MS)
}

fn inbox_error_from_command(message: &str) -> InboxError {
    let rate_limited = rate_limited(message);
    InboxError {
        message: summarize_inbox_error(message),
        reason: if rate_limited { "rate-limited" } else { "unavailable" },
    }
}

fn involvement_error_from_command(message: &str) -> InboxError {
    let rate_limited = rate_limited(message);
    InboxError {
        message: if rate_limited {
            "GitHub rate limit reached.".to_string()
        } else {
            format!(
                "Older items involving you could not be loaded: {}",
                summarize_inbox_error(message)
            )
        },
        reason: if rate_limited { "rate-limited" } else { "unavailable" },
    }
}

fn is_current_generation(state: &InboxSnapshotState, key: &str, generation: u64) -> bool {
    state.generations.get(key).copied().unwrap_or(0) == generation
}

fn store_inbox_entry(key: &str, generation: u64, entry: &InboxEntry) {
    let mut state = INBOX_SNAPSHOT_STATE.lock().unwrap();
    if !is_current_generation(&state, key, generation) {
        return;
    }
    state.entries.remove(key);
    state.order.retain(|existing| existing != key);
    state.entries.insert(key.to_string(), entry.clone());
    state.order.push_back(key.to_string());
    state.full_read_required.remove(key);
    while state.entries.len() > GITHUB_INBOX_SNAPSHOT_CAPACITY {
        let Some(oldest) = state.order.pop_front() else {
            break;
        };
        state.entries.remove(&oldest);
    }
}

fn rate_limit_parts(entry: &InboxEntry) -> Vec<(i64, u64)> {
    let mut parts = Vec::new();
    for key in ["rateLimit", "mineRateLimit"] {
        if let Some(rate_limit) = entry.response.pointer(&format!("/data/{key}")) {
            let remaining = non_negative(rate_limit.get("remaining").unwrap_or(&Value::Null));
            let reset_at = rate_limit
                .get("resetAt")
                .and_then(Value::as_str)
                .and_then(parse_iso_unix_ms);
            if let Some(reset_at) = reset_at {
                parts.push((remaining, reset_at));
            }
        }
    }
    parts
}

fn record_inbox_rate_limit(entry: &InboxEntry) {
    let parts = rate_limit_parts(entry);
    let Some((remaining, reset_at)) = parts.into_iter().min_by_key(|(remaining, _)| *remaining) else {
        return;
    };
    let mut state = INBOX_SNAPSHOT_STATE.lock().unwrap();
    state.latest_rate_limit = Some((remaining, reset_at));
    if remaining < GITHUB_INBOX_RATE_LIMIT_FLOOR {
        state.paused_until_ms = state.paused_until_ms.max(reset_at);
    }
}

fn pause_after_rate_limit_error(failed_at: u64) -> u64 {
    let mut state = INBOX_SNAPSHOT_STATE.lock().unwrap();
    let known_reset = state.latest_rate_limit.and_then(|(remaining, reset_at)| {
        (reset_at > failed_at && remaining < GITHUB_INBOX_RATE_LIMIT_FLOOR).then_some(reset_at)
    });
    let paused_until = known_reset.unwrap_or(failed_at + GITHUB_INBOX_RATE_LIMIT_FALLBACK_PAUSE_MS);
    state.paused_until_ms = state.paused_until_ms.max(paused_until);
    state.paused_until_ms
}

fn stale_after_inbox_failure(
    key: &str,
    generation: u64,
    entry: Option<InboxEntry>,
    error: InboxError,
) -> InboxLoad {
    let failed_at = unix_time_ms();
    if error.reason == "rate-limited" {
        return InboxLoad {
            entry,
            error: Some(error),
            retry_at_ms: Some(pause_after_rate_limit_error(failed_at)),
        };
    }
    let mut state = INBOX_SNAPSHOT_STATE.lock().unwrap();
    if !is_current_generation(&state, key, generation) {
        return InboxLoad {
            entry,
            error: Some(error),
            retry_at_ms: None,
        };
    }
    let count = state.failures.get(key).map_or(0, |failure| failure.count) + 1;
    let retry_at_ms = failed_at + github_inbox_failure_backoff_ms(count);
    state.failures.insert(
        key.to_string(),
        InboxFailure {
            count,
            retry_at_ms,
            error: error.clone(),
        },
    );
    InboxLoad {
        entry,
        error: Some(error),
        retry_at_ms: Some(retry_at_ms),
    }
}

fn parse_github_api_include_headers(stdout: &str) -> (Option<i32>, Option<String>) {
    let header_end = stdout
        .find("\r\n\r\n")
        .or_else(|| stdout.find("\n\n"))
        .unwrap_or(stdout.len());
    let header_block = &stdout[..header_end];
    let mut lines = header_block.lines();
    let status = lines.next().and_then(|line| {
        let line = line.trim();
        line.starts_with("HTTP/")
            .then(|| line.split_whitespace().nth(1)?.parse::<i32>().ok())
            .flatten()
    });
    let etag = lines.filter_map(|line| {
        let line = line.trim();
        line.to_lowercase()
            .starts_with("etag:")
            .then(|| line.split_once(':').map(|(_, value)| value.trim().to_string()))
            .flatten()
    }).find(|etag| !etag.is_empty());
    (status, etag)
}

struct InboxProbe {
    changed: bool,
    etag: Option<String>,
}

fn probe_inbox_changes(repository: &str, cwd: &str, etag: Option<&str>) -> Result<InboxProbe, String> {
    let mut args = vec![
        "api".into(),
        "--hostname".into(),
        GITHUB_HOST.into(),
        "-i".into(),
    ];
    if let Some(etag) = etag {
        args.push("-H".into());
        args.push(format!("If-None-Match: {etag}"));
    }
    args.push(format!(
        "repos/{repository}/issues?state=all&sort=updated&direction=desc&per_page=1"
    ));
    let output = with_github_read(|| {
        gh_run_with_options(
            &args,
            cwd,
            GhRunOptions {
                allow_nonzero_exit: true,
                max_buffer_bytes: 1024 * 1024,
                ..GhRunOptions::default()
            },
        )
    })?;
    if output.timed_out {
        return Err(normalize_gh_timeout_output_error(&args, &output.stderr));
    }
    let (status, response_etag) = parse_github_api_include_headers(&output.stdout);
    if status == Some(304) && etag.is_some() {
        return Ok(InboxProbe { changed: false, etag: None });
    }
    if status.is_some_and(|status| (200..300).contains(&status)) {
        return Ok(InboxProbe { changed: true, etag: response_etag });
    }
    let status_line = status.map_or_else(|| "no HTTP status".to_string(), |status| format!("HTTP {status}"));
    let detail = format!(
        "gh api change probe failed ({status_line}). {}",
        output.stderr.trim()
    );
    if is_global_github_cli_error_message(&detail) || is_github_rate_limit_message(&detail) {
        return Err(normalize_gh_process_error(detail));
    }
    Err(github_cli_error_message(format!("GitHub CLI command failed: {detail}")))
}

enum InboxReadResult {
    Unchanged,
    Entry(InboxEntry),
}

fn read_inbox_snapshot(
    repository: &str,
    state: &str,
    sort: &str,
    cwd: &str,
    conditional_etag: Option<String>,
) -> Result<InboxReadResult, WsErr> {
    let probe = match probe_inbox_changes(repository, cwd, conditional_etag.as_deref()) {
        Ok(probe) => probe,
        Err(error) if rate_limited(&error) || is_global_github_cli_error_message(&error) => {
            return Err(err(error));
        }
        Err(_) => InboxProbe { changed: true, etag: None },
    };
    if !probe.changed {
        return Ok(InboxReadResult::Unchanged);
    }
    let probe_etag = probe.etag;
    let (resp, inv_resp) = std::thread::scope(|scope| {
        let inbox_read = scope.spawn(|| {
            with_github_read(|| graphql(&inbox_query(sort), &inbox_vars(repository, state), cwd))
        });
        let involvement_read = scope.spawn(|| {
            with_github_read(|| {
                graphql(
                    &involvement_query(),
                    &[
                        "-f".into(),
                        format!("mineQuery=repo:{repository} is:{state} involves:@me sort:{sort}-desc"),
                    ],
                    cwd,
                )
            })
        });
        (
            inbox_read.join().unwrap_or_else(|_| Err("GitHub inbox read worker panicked.".into())),
            involvement_read.join().unwrap_or_else(|_| Err("GitHub involvement read worker panicked.".into())),
        )
    });
    let mut response = match resp {
        Ok(response) => response,
        Err(error) => return Err(err(error)),
    };
    let mut involvement_error = None;
    match inv_resp {
        Ok(involvement) => {
            if let Some(data) = response.get_mut("data").and_then(Value::as_object_mut) {
                data.insert(
                    "mine".into(),
                    involvement.pointer("/data/mine").cloned().unwrap_or(Value::Null),
                );
                data.insert(
                    "mineRateLimit".into(),
                    involvement.pointer("/data/rateLimit").cloned().unwrap_or(Value::Null),
                );
            }
        }
        Err(error) => {
            if is_global_github_cli_error_message(&error) {
                return Err(err(error));
            }
            involvement_error = Some(involvement_error_from_command(&error));
        }
    }
    let read_at = unix_time_ms();
    let etag = if involvement_error.is_none() {
        probe_etag
    } else {
        None
    };
    Ok(InboxReadResult::Entry(InboxEntry {
        response,
        etag,
        fetched_at_ms: read_at,
        validated_at_ms: read_at,
        involvement_error,
    }))
}

#[derive(Clone)]
enum PinLookup {
    Found(Value),
    NotFound,
}

fn inbox_items_query(numbers: &[i64]) -> String {
    let selections = numbers
        .iter()
        .map(|number| {
            format!(
                "    item_{number}: issueOrPullRequest(number: {number}) {{ __typename ...InboxPullRequestFields ...InboxIssueFields }}"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "query($owner: String!, $name: String!) {{\n  rateLimit {{ cost remaining resetAt }}\n  repository(owner: $owner, name: $name) {{\n{selections}\n  }}\n}}\n{}",
        inbox_fragments()
    )
}

fn load_repository_inbox_items_uncached(
    repository: &str,
    cwd: &str,
    numbers: &[i64],
) -> Result<HashMap<i64, PinLookup>, String> {
    let (owner, name) = repository.split_once('/').unwrap_or(("", ""));
    let args = vec![
        "api".into(),
        "graphql".into(),
        "--hostname".into(),
        GITHUB_HOST.into(),
        "-f".into(),
        format!("query={}", inbox_items_query(numbers)),
        "-F".into(),
        format!("owner={owner}"),
        "-F".into(),
        format!("name={name}"),
    ];
    let output = with_github_read(|| {
        gh_run_with_options(
            &args,
            cwd,
            GhRunOptions {
                allow_nonzero_exit: true,
                ..GhRunOptions::default()
            },
        )
    })?;
    if output.timed_out {
        return Err(normalize_gh_timeout_output_error(&args, &output.stderr));
    }
    if output.code != 0 && !output.stdout.trim_start().starts_with('{') {
        note_github_command_failure(&output.stderr);
        return Err(normalize_gh_exit_error(&args, &output));
    }
    let response: Value = serde_json::from_str(output.stdout.trim())
        .map_err(|_| "GitHub CLI returned invalid inbox item JSON.".to_string())?;
    let mut not_found = HashSet::new();
    let mut other_errors = Vec::new();
    for error in get(&response, "errors").as_array().cloned().unwrap_or_default() {
        let path = get(&error, "path").as_array().cloned().unwrap_or_default();
        let alias = path.get(1).and_then(Value::as_str).unwrap_or("");
        let number = alias
            .strip_prefix("item_")
            .and_then(|suffix| suffix.parse::<i64>().ok());
        if str_at(&error, "type") == "NOT_FOUND"
            && path.first().and_then(Value::as_str) == Some("repository")
            && number.is_some()
        {
            not_found.insert(number.unwrap());
        } else {
            other_errors.push(error);
        }
    }
    if !other_errors.is_empty() {
        let detail = other_errors
            .iter()
            .filter_map(|error| opt_str(get(&error, "message")))
            .next()
            .unwrap_or_else(|| "GitHub GraphQL returned errors.".to_string());
        let rate_limited = other_errors.iter().any(|error| {
            matches!(str_at(error, "type"), "RATE_LIMITED" | "RATE_LIMIT")
                || is_github_rate_limit_message(str_at(error, "message"))
        });
        return Err(if rate_limited {
            github_cli_error_message(
                "GitHub rate limit reached. Synara will retry after the limit resets.".to_string(),
            )
        } else {
            github_cli_error_message(format!("GitHub CLI command failed: {detail}"))
        });
    }
    let repository_value = get(&response, "data").get("repository").cloned().unwrap_or(Value::Null);
    if repository_value.is_null() {
        return Err(github_cli_error_message(
            "GitHub CLI command failed: GitHub returned an incomplete inbox item response.".into(),
        ));
    }
    let mut results = HashMap::new();
    for number in numbers {
        let node = repository_value
            .get(format!("item_{number}"))
            .cloned()
            .unwrap_or(Value::Null);
        let typename = get(&node, "__typename").as_str().unwrap_or("");
        let node_number = non_negative(get(&node, "number"));
        if matches!(typename, "PullRequest" | "Issue") && node_number == *number {
            results.insert(*number, PinLookup::Found(node));
        } else if not_found.contains(number) {
            results.insert(*number, PinLookup::NotFound);
        }
    }
    Ok(results)
}

fn pin_lookup_cache_value(results: &HashMap<i64, PinLookup>) -> Value {
    Value::Array(
        results
            .iter()
            .map(|(number, lookup)| match lookup {
                PinLookup::Found(node) => json!({"number": number, "tag": "found", "node": node}),
                PinLookup::NotFound => json!({"number": number, "tag": "not-found"}),
            })
            .collect(),
    )
}

fn pin_lookup_from_cache_value(value: Value) -> HashMap<i64, PinLookup> {
    let mut results = HashMap::new();
    for row in value.as_array().cloned().unwrap_or_default() {
        let number = non_negative(get(&row, "number"));
        if number <= 0 {
            continue;
        }
        match str_at(&row, "tag") {
            "found" => {
                results.insert(number, PinLookup::Found(get(&row, "node").clone()));
            }
            "not-found" => {
                results.insert(number, PinLookup::NotFound);
            }
            _ => {}
        }
    }
    results
}

fn load_repository_inbox_items(
    repository: &str,
    state: &str,
    fetched_at_ms: u64,
    cwd: &str,
    numbers: &[i64],
) -> Result<HashMap<i64, PinLookup>, WsErr> {
    let mut sorted = numbers.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let key = format!(
        "{}\u{0}{}\u{0}{}\u{0}{}",
        repository.to_lowercase(),
        state,
        fetched_at_ms,
        sorted.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
    );
    PIN_RECOVERY_CACHE
        .get(&key, || {
            load_repository_inbox_items_uncached(repository, cwd, &sorted)
                .map(|results| pin_lookup_cache_value(&results))
                .map_err(err)
        })
        .map(pin_lookup_from_cache_value)
}

fn load_inbox_snapshot(
    repository: &str,
    state: &str,
    sort: &str,
    cwd: &str,
    requested_force_refresh: bool,
) -> InboxLoad {
    let key = inbox_snapshot_key(repository, state, sort);
    let started_at = unix_time_ms();
    let (existing, force_refresh, generation, full_read_required) = {
        let mut state = INBOX_SNAPSHOT_STATE.lock().unwrap();
        let existing = state.entries.get(&key).cloned();
        let full_read_required = state.full_read_required.contains(&key);
        let force_refresh = requested_force_refresh
            && !(
                existing.as_ref().is_some_and(|entry| entry.involvement_error.is_none())
                    && !full_read_required
                    && existing.as_ref().is_some_and(|entry| {
                        started_at.saturating_sub(entry.fetched_at_ms) < GITHUB_INBOX_FORCE_REFRESH_COOLDOWN_MS
                    })
            );
        let generation = state.generations.get(&key).copied().unwrap_or(0) + u64::from(force_refresh);
        if force_refresh {
            state.generations.insert(key.clone(), generation);
            state.failures.remove(&key);
        }
        (existing, force_refresh, generation, full_read_required)
    };
    if force_refresh {
        INBOX_SNAPSHOT_IN_FLIGHT.invalidate(&key);
    }

    if !force_refresh
        && let Some(entry) = &existing
        && entry.involvement_error.is_none()
    {
        let fresh = {
            let state = INBOX_SNAPSHOT_STATE.lock().unwrap();
            !state.full_read_required.contains(&key)
                && started_at.saturating_sub(entry.validated_at_ms) < GITHUB_INBOX_SNAPSHOT_TTL_MS
        };
        if fresh {
            return InboxLoad {
                entry: Some(entry.clone()),
                error: None,
                retry_at_ms: None,
            };
        }
    }

    let failure = {
        let state = INBOX_SNAPSHOT_STATE.lock().unwrap();
        state.failures.get(&key).cloned()
    };
    if !force_refresh
        && let Some(failure) = failure
        && failure.retry_at_ms > started_at
    {
        return InboxLoad {
            entry: existing,
            error: Some(failure.error),
            retry_at_ms: Some(failure.retry_at_ms),
        };
    }

    let paused_until = {
        let state = INBOX_SNAPSHOT_STATE.lock().unwrap();
        state.paused_until_ms
    };
    if paused_until > started_at {
        return InboxLoad {
            entry: existing,
            error: Some(InboxError {
                message: "GitHub rate limit is nearly exhausted; waiting for it to reset.".into(),
                reason: "rate-limited",
            }),
            retry_at_ms: Some(paused_until),
        };
    }

    let conditional_probe_etag = existing.as_ref().and_then(|entry| {
        (!force_refresh
            && !full_read_required
            && started_at.saturating_sub(entry.fetched_at_ms) < GITHUB_INBOX_MAX_PROBE_EXTENSION_MS)
            .then(|| entry.etag.clone())
            .flatten()
    });
    let result = INBOX_SNAPSHOT_IN_FLIGHT.get(&key, || {
        read_inbox_snapshot(repository, state, sort, cwd, conditional_probe_etag).map(|read| match read {
            InboxReadResult::Unchanged => json!({ "probeUnchanged": true }),
            InboxReadResult::Entry(entry) => cache_value_from_inbox_entry(&entry),
        })
    });
    match result {
        Ok(cache_value) if cache_value.get("probeUnchanged").and_then(Value::as_bool) == Some(true) => {
            let Some(mut extended) = existing.clone() else {
                return stale_after_inbox_failure(
                    &key,
                    generation,
                    None,
                    InboxError {
                        message: "GitHub inbox change probe returned unchanged without a cached snapshot.".into(),
                        reason: "unavailable",
                    },
                );
            };
            extended.validated_at_ms = unix_time_ms();
            store_inbox_entry(&key, generation, &extended);
            {
                let mut state = INBOX_SNAPSHOT_STATE.lock().unwrap();
                if is_current_generation(&state, &key, generation) {
                    state.failures.remove(&key);
                }
            }
            InboxLoad {
                entry: Some(extended),
                error: None,
                retry_at_ms: None,
            }
        }
        Ok(cache_value) => {
            let entry = inbox_entry_from_cache_value(cache_value);
            record_inbox_rate_limit(&entry);
            store_inbox_entry(&key, generation, &entry);
            if let Some(error) = entry.involvement_error.clone() {
                return stale_after_inbox_failure(&key, generation, Some(entry), error);
            }
            {
                let mut state = INBOX_SNAPSHOT_STATE.lock().unwrap();
                if is_current_generation(&state, &key, generation) {
                    state.failures.remove(&key);
                }
            }
            InboxLoad {
                entry: Some(entry),
                error: None,
                retry_at_ms: None,
            }
        }
        Err(error) => {
            let existing = {
                let state = INBOX_SNAPSHOT_STATE.lock().unwrap();
                state.entries.get(&key).cloned()
            };
            let error = inbox_error_from_command(&error.0);
            if is_global_github_cli_error_message(&error.message) {
                // gh setup failures affect every repository. They are retried on the
                // next request instead of entering repository-specific backoff.
                return InboxLoad {
                    entry: existing,
                    error: Some(error),
                    retry_at_ms: None,
                };
            }
            stale_after_inbox_failure(&key, generation, existing, error)
        }
    }
}

pub(crate) fn invalidate_inbox_repository(repository: &str) {
    let repository_key = repository.to_lowercase();
    for state in ["open", "closed"] {
        for sort in ["created", "updated"] {
            let key = inbox_snapshot_key(repository, state, sort);
            {
                let mut snapshot_state = INBOX_SNAPSHOT_STATE.lock().unwrap();
                let generation = snapshot_state.generations.get(&key).copied().unwrap_or(0) + 1;
                snapshot_state.generations.insert(key.clone(), generation);
                snapshot_state.full_read_required.insert(key.clone());
            }
            INBOX_SNAPSHOT_IN_FLIGHT.invalidate(&key);
        }
    }
    let repository_matches = |key: &str| {
        key.split('\u{0}')
            .next()
            .is_some_and(|repository| repository == repository_key)
    };
    PIN_RECOVERY_CACHE.invalidate_where(&repository_matches);
    ISSUE_DETAIL_CACHE.invalidate_where(&repository_matches);
}

fn list_error(
    project: &Project,
    repository: Value,
    message: String,
    reason: &str,
    retry_at: Value,
    showing_cached_data: bool,
) -> Value {
    json!({
        "projectId": project.id,
        "projectTitle": project.title,
        "repository": repository,
        "message": message,
        "reason": reason,
        "retryAt": retry_at,
        "showingCachedData": showing_cached_data,
    })
}

fn rate_limited(message: &str) -> bool {
    message.to_lowercase().contains("rate limit")
}

fn is_global_github_cli_error_message(message: &str) -> bool {
    message.contains("GitHub CLI (`gh`) is required but not available on PATH")
        || message.contains("GitHub CLI is not authenticated")
}

fn github_setup_rpc_error(message: &str) -> WsErr {
    let reason = if message.contains("required but not available on PATH") {
        "gh-not-installed"
    } else {
        "gh-not-authenticated"
    };
    crate::pull_requests::unavailable(reason, summarize_inbox_error(message))
}

fn github_inbox_rate_limit_rpc_error(retry_at_ms: u64) -> WsErr {
    let retry_at = iso_from_unix_ms(retry_at_ms);
    let reason = Box::leak(format!("rate-limited\u{1f}{retry_at}").into_boxed_str());
    WsErr(
        "GitHub rate limit reached. Code review will refresh after the limit resets.".to_string(),
        Some(Box::leak(format!("PR_UNAVAILABLE:{reason}").into_boxed_str())),
    )
}

// ---------------------------------------------------------------------------------------------
// githubInbox.list
// ---------------------------------------------------------------------------------------------

const PULL_REQUEST_PIN_RECOVERY_LIMIT: usize = 24;

struct PinRecoveryContext {
    repository: String,
    cwd: String,
    fetched_at_ms: u64,
    truncated: bool,
    viewer: String,
    involved: HashSet<i64>,
    review_requested: HashSet<i64>,
}

fn project_pin_identity(project_id: &str, repository: &str, number: i64) -> String {
    format!("{project_id}\u{0}{}\u{0}{number}", repository.trim().to_lowercase())
}

fn select_recoverable_pins(
    pins: &[ProjectPin],
    present_keys: &HashSet<String>,
    repository_keys_by_project: &HashMap<String, HashSet<String>>,
    contexts: &[PinRecoveryContext],
    repo_projects: &BTreeMap<String, Vec<&Project>>,
) -> Vec<ProjectPin> {
    pins.iter()
        .filter(|pin| {
            let repository = pin.repository_key.trim().to_lowercase();
            let Some(context) = contexts
                .iter()
                .find(|context| context.repository.trim().eq_ignore_ascii_case(&repository))
            else {
                return false;
            };
            context.truncated
                && repo_projects
                    .get(&context.repository)
                    .is_some_and(|owners| owners.iter().any(|project| project.id == pin.project_id))
                && repository_keys_by_project
                    .get(&pin.project_id)
                    .is_some_and(|repositories| repositories.contains(&repository))
                && !present_keys.contains(&project_pin_identity(
                    &pin.project_id,
                    &repository,
                    pin.number,
                ))
        })
        .cloned()
        .collect()
}

fn push_pin_recovery_error(
    errors: &mut Vec<Value>,
    error_keys: &mut HashSet<String>,
    project: &Project,
    repository: &str,
    message: String,
) {
    if error_keys.insert(format!("{}\u{0}{message}", project.id)) {
        errors.push(list_error(
            project,
            json!(repository),
            message,
            "unavailable",
            Value::Null,
            false,
        ));
    }
}

fn run_indexed_jobs<T: Send>(
    len: usize,
    concurrency: usize,
    job: &(dyn Fn(usize) -> T + Sync),
) -> Vec<T> {
    let mut initial = Vec::with_capacity(len);
    initial.resize_with(len, || None);
    if len == 0 {
        return Vec::new();
    }
    let results = std::sync::Mutex::new(initial);
    let (tx, rx) = std::sync::mpsc::channel::<usize>();
    for index in 0..len {
        let _ = tx.send(index);
    }
    drop(tx);
    let rx = std::sync::Arc::new(std::sync::Mutex::new(rx));
    std::thread::scope(|scope| {
        let workers = len.min(concurrency.max(1));
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let rx = rx.clone();
            let results = &results;
            handles.push(scope.spawn(move || {
                loop {
                    let index = {
                        let Ok(receiver) = rx.lock() else {
                            return;
                        };
                        receiver.recv()
                    };
                    let Ok(index) = index else {
                        return;
                    };
                    let result = job(index);
                    if let Ok(mut results) = results.lock() {
                        results[index] = Some(result);
                    }
                }
            }));
        }
        for handle in handles {
            let _ = handle.join();
        }
    });
    results
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .into_iter()
        .enumerate()
        .map(|(index, result)| result.unwrap_or_else(|| panic!("indexed job {index} did not complete")))
        .collect()
}

fn resolve_project_inventories(projects: &[Project]) -> Vec<Result<Vec<String>, WsErr>> {
    run_indexed_jobs(projects.len(), 6, &|index| {
        crate::pull_requests::resolve_repositories_cached(&projects[index].workspace_root)
    })
}


const GITLAB_PROJECT_CACHE_TTL: std::time::Duration = std::time::Duration::from_millis(5 * 60_000);
const GITLAB_PROJECT_CACHE_CAPACITY: usize = 256;

static GITLAB_PROJECT_CACHE: std::sync::LazyLock<crate::pull_requests::KeyedSingleFlightCache> =
    std::sync::LazyLock::new(|| {
        crate::pull_requests::KeyedSingleFlightCache::new(
            GITLAB_PROJECT_CACHE_TTL,
            GITLAB_PROJECT_CACHE_CAPACITY,
        )
    });

const GITLAB_LIST_CACHE_CAPACITY: usize = 64;
const GITLAB_DETAIL_CACHE_CAPACITY: usize = 64;

static GITLAB_LIST_CACHE: std::sync::LazyLock<crate::pull_requests::KeyedSingleFlightCache> =
    std::sync::LazyLock::new(|| {
        crate::pull_requests::KeyedSingleFlightCache::new(
            std::time::Duration::from_millis(GITHUB_INBOX_SNAPSHOT_TTL_MS),
            GITLAB_LIST_CACHE_CAPACITY,
        )
    });
static GITLAB_ISSUE_DETAIL_CACHE: std::sync::LazyLock<crate::pull_requests::KeyedSingleFlightCache> =
    std::sync::LazyLock::new(|| {
        crate::pull_requests::KeyedSingleFlightCache::new(
            std::time::Duration::from_millis(GITHUB_ITEM_DETAIL_CACHE_TTL_MS),
            GITLAB_DETAIL_CACHE_CAPACITY,
        )
    });

pub(crate) fn invalidate_gitlab_project_inventories() {
    GITLAB_PROJECT_CACHE.invalidate_where(|_| true);
}

fn resolve_gitlab_project_cached(project: &Project) -> Option<crate::gitlab_mrs::GitLabProjectRef> {
    let value = GITLAB_PROJECT_CACHE
        .get(&project.workspace_root, || {
            Ok(
                match crate::gitlab_mrs::resolve_gitlab_project_in_cwd(&project.workspace_root) {
                    Some(reference) => json!({
                        "host": reference.host,
                        "path": reference.path,
                    }),
                    None => Value::Null,
                },
            )
        })
        .ok()?;
    let host = value.get("host").and_then(Value::as_str)?.to_string();
    let path = value.get("path").and_then(Value::as_str)?.to_string();
    Some(crate::gitlab_mrs::GitLabProjectRef { host, path })
}

struct InboxSnapshotJob {
    repository: String,
    state: String,
    sort: String,
    cwd: String,
    force_refresh: bool,
}

fn load_inbox_snapshots(jobs: &[InboxSnapshotJob]) -> Vec<InboxLoad> {
    run_indexed_jobs(jobs.len(), 6, &|index| {
        let job = &jobs[index];
        load_inbox_snapshot(
            &job.repository,
            &job.state,
            &job.sort,
            &job.cwd,
            job.force_refresh,
        )
    })
}

fn list(payload: &Value) -> Result<Value, WsErr> {
    let state = str_at(payload, "state");
    let state = if state == "closed" { "closed" } else { "open" };
    let sort = str_at(payload, "sort");
    let sort = if sort == "created" {
        "created"
    } else {
        "updated"
    };
    let force_refresh = get(payload, "forceRefresh").as_bool().unwrap_or(false);

    let projects = live_projects();
    if force_refresh {
        for project in &projects {
            crate::pull_requests::invalidate_repository_inventory(&project.workspace_root);
        }
        GITLAB_PROJECT_CACHE.invalidate_where(|_| true);
        GITLAB_LIST_CACHE.invalidate_where(|_| true);
    }
    let include_upstreams = crate::server_settings::current()
        .get("githubInboxIncludeUpstreams")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let inventory_results = resolve_project_inventories(&projects);
    let pin_rows = pin_rows();
    let pin_set = pins_from_rows(&pin_rows);
    let mut repo_projects: BTreeMap<String, Vec<&Project>> = BTreeMap::new();
    let mut gitlab_repo_projects: Vec<(String, Vec<&Project>)> = Vec::new();
    let mut gitlab_group_indexes: HashMap<String, usize> = HashMap::new();
    let gitlab_references = run_indexed_jobs(projects.len(), 6, &|index| {
        resolve_gitlab_project_cached(&projects[index])
    });
    for (project, reference) in projects.iter().zip(gitlab_references) {
        if let Some(reference) = reference {
            let repository = crate::gitlab_mrs::gitlab_repository_reference(&reference);
            let key = repository.to_lowercase();
            let group_index = match gitlab_group_indexes.get(&key) {
                Some(index) => *index,
                None => {
                    let index = gitlab_repo_projects.len();
                    gitlab_group_indexes.insert(key, index);
                    gitlab_repo_projects.push((repository, Vec::new()));
                    index
                }
            };
            let owners = &mut gitlab_repo_projects[group_index].1;
            if !owners.iter().any(|owner| owner.id == project.id) {
                owners.push(project);
            }
        }
    }
    let mut repository_group_canonical: HashMap<String, String> = HashMap::new();
    let mut repository_keys_by_project: HashMap<String, HashSet<String>> = HashMap::new();
    let mut authoritative_inventory_projects: HashSet<String> = HashSet::new();
    let mut inventory_incomplete = false;
    let mut errors: Vec<Value> = Vec::new();

    for (p, inventory) in projects.iter().zip(inventory_results) {
        match inventory {
            Ok(repos) => {
                authoritative_inventory_projects.insert(p.id.clone());
                repository_keys_by_project.insert(
                    p.id.clone(),
                    repos.iter().map(|repo| repo.trim().to_lowercase()).collect(),
                );
                // Upstream's inbox defaults to the preferred remote only unless
                // `githubInboxIncludeUpstreams` is enabled; the full inventory
                // remains authoritative for access checks and pin ownership.
                let inbox_repos: &[String] = if include_upstreams {
                    &repos
                } else {
                    &repos[..repos.len().min(1)]
                };
                for repo in inbox_repos {
                    // GitLab is resolved independently from the GitHub inventory:
                    // a workspace can prefer a GitHub remote while still carrying a
                    // GitLab remote, and upstream scans all preferred remotes for it.
                    if crate::gitlab_mrs::is_gitlab_repo(repo) {
                        continue;
                    }
                    let key = repo.trim().to_lowercase();
                    let canonical = repository_group_canonical
                        .entry(key)
                        .or_insert_with(|| repo.clone())
                        .clone();
                    let owners = repo_projects.entry(canonical).or_default();
                    if !owners.iter().any(|owner| owner.id == p.id) {
                        owners.push(p);
                    }
                }
            }
            Err(e) => {
                inventory_incomplete = true;
                errors.push(list_error(p, Value::Null, e.0, "unavailable", Value::Null, false));
            }
        }
    }

    for pin in &pin_rows {
        let repository = pin.repository_key.trim().to_lowercase();
        if !authoritative_inventory_projects.contains(&pin.project_id)
            || repository_keys_by_project
                .get(&pin.project_id)
                .is_some_and(|repositories| repositories.contains(&repository))
        {
            continue;
        }
        if let Err(error) = set_pin_stored(&pin.project_id, &pin.repository_key, pin.number, false) {
            if let Some(project) = projects.iter().find(|project| project.id == pin.project_id) {
                errors.push(list_error(
                    project,
                    json!(pin.repository_key),
                    format!("Stale pin cleanup failed: {error}"),
                    "unavailable",
                    Value::Null,
                    false,
                ));
            }
        }
    }

    let snapshot_jobs: Vec<InboxSnapshotJob> = repo_projects
        .iter()
        .filter(|(repo, _)| !crate::gitlab_mrs::is_gitlab_repo(repo))
        .map(|(repo, owners)| InboxSnapshotJob {
            repository: (*repo).clone(),
            state: state.to_string(),
            sort: sort.to_string(),
            cwd: owners[0].workspace_root.clone(),
            force_refresh,
        })
        .collect();
    let mut snapshot_loads: HashMap<String, InboxLoad> = snapshot_jobs
        .iter()
        .map(|job| job.repository.to_lowercase())
        .zip(load_inbox_snapshots(&snapshot_jobs))
        .collect();

    let mut items: Vec<Value> = Vec::new();
    let mut batches: Vec<Value> = Vec::new();
    let mut gitlab_batches: Vec<Value> = Vec::new();
    let mut viewer: Option<String> = None;
    let mut rate_limit: Option<Value> = None;
    let mut review_requested_count: i64 = 0;
    let mut review_incomplete = inventory_incomplete;
    let mut recovery_contexts: Vec<PinRecoveryContext> = Vec::new();
    let github_snapshot_count = snapshot_jobs.len();
    let mut has_gitlab_rows = false;
    let mut global_snapshot_error: Option<String> = None;
    let mut rate_limited_empty_count = 0usize;
    let mut rate_limit_retry_at_ms = 0u64;

    let gitlab_loads = run_indexed_jobs(gitlab_repo_projects.len(), 4, &|index| {
        let (repo, owners) = &gitlab_repo_projects[index];
        let cache_key = format!("{}\u{0}{}\u{0}{}", repo.to_lowercase(), state, sort);
        GITLAB_LIST_CACHE.get(&cache_key, || {
            crate::gitlab_mrs::list_issues(repo, state, sort, &owners[0].workspace_root).map(
                |(issues, truncated)| json!({"issues": issues, "truncated": truncated}),
            )
        })
    });
    for ((repo, owners), load) in gitlab_repo_projects.iter().zip(gitlab_loads) {
        match load {
            Ok(value) => {
                let issues = get(&value, "issues").as_array().cloned().unwrap_or_default();
                let truncated = get(&value, "truncated").as_bool().unwrap_or(false);
                if !issues.is_empty() {
                    has_gitlab_rows = true;
                }
                gitlab_batches.push(json!({
                    "repository": repo,
                    "projectIds": owners.iter().map(|p| p.id.clone()).collect::<Vec<_>>(),
                    "truncatedPullRequests": false,
                    "truncatedIssues": truncated,
                    "fetchedAt": now_iso(),
                }));
                for issue in &issues {
                    items.push(gitlab_issue_entry(issue, repo, owners));
                }
            }
            Err(e) => {
                for p in owners {
                    errors.push(list_error(
                        p,
                        json!(repo),
                        e.0.clone(),
                        "unavailable",
                        Value::Null,
                        false,
                    ));
                }
            }
        }
    }

    for (repo, owners) in &repo_projects {
        let cwd = &owners[0].workspace_root;
        let load = snapshot_loads
            .remove(&repo.to_lowercase())
            .unwrap_or_else(|| panic!("missing inbox snapshot load for {repo}"));
        if let Some(error) = &load.error {
            if global_snapshot_error.is_none() && is_global_github_cli_error_message(&error.message) {
                global_snapshot_error = Some(error.message.clone());
            }
            if error.reason == "rate-limited" && load.entry.is_none() {
                rate_limited_empty_count += 1;
                rate_limit_retry_at_ms = rate_limit_retry_at_ms.max(load.retry_at_ms.unwrap_or(0));
            }
            let retry_at = load
                .retry_at_ms
                .map(iso_from_unix_ms)
                .map_or(Value::Null, |iso| json!(iso));
            for p in owners {
                errors.push(list_error(
                    p,
                    json!(repo),
                    error.message.clone(),
                    error.reason,
                    retry_at.clone(),
                    load.entry.is_some(),
                ));
            }
            if load.entry.is_none() {
                review_incomplete = true;
            }
        }
        let Some(entry) = load.entry else {
            continue;
        };
        let resp = entry.response.clone();

        let data = get(&resp, "data");
        let repo_viewer = opt_str(get(data, "viewer").get("login").unwrap_or(&Value::Null));
        if viewer.is_none() {
            viewer = repo_viewer.clone();
        }
        for key in ["rateLimit", "mineRateLimit"] {
            if let Some(rl) = data.get(key).and_then(|r| {
                let remaining = non_negative(get(r, "remaining"));
                opt_str(get(r, "resetAt"))
                    .map(|reset| json!({"remaining": remaining, "resetAt": reset}))
            }) {
                rate_limit = Some(rl);
            }
        }
        let repository = get(data, "repository");
        if repository.is_null() {
            for p in owners {
                errors.push(list_error(
                    p,
                    json!(repo),
                    "GitHub repository lookup failed.".into(),
                    "unavailable",
                    Value::Null,
                    false,
                ));
            }
            review_incomplete = true;
            continue;
        }

        let pr_total = non_negative(
            get(repository, "pullRequests")
                .get("totalCount")
                .unwrap_or(&Value::Null),
        );
        let issue_total = non_negative(
            get(repository, "issues")
                .get("totalCount")
                .unwrap_or(&Value::Null),
        );
        let truncated = pr_total > PAGE_SIZE as i64 || issue_total > PAGE_SIZE as i64;
        batches.push(json!({
            "repository": repo,
            "projectIds": owners.iter().map(|p| p.id.clone()).collect::<Vec<_>>(),
            "truncatedPullRequests": pr_total > PAGE_SIZE as i64,
            "truncatedIssues": issue_total > PAGE_SIZE as i64,
            "totalPullRequests": pr_total,
            "totalIssues": issue_total,
            "fetchedAt": iso_from_unix_ms(entry.fetched_at_ms),
        }));

        let mut involved: HashSet<i64> = HashSet::new();
        for n in nodes(data, "mine") {
            let num = non_negative(get(&n, "number"));
            if num > 0 {
                involved.insert(num);
            }
        }
        let mut review_requested: HashSet<i64> = HashSet::new();
        if state == "open" {
            let rr = get(data, "reviewRequested");
            review_requested_count += non_negative(get(rr, "issueCount"));
            for n in nodes(data, "reviewRequested") {
                let num = non_negative(get(&n, "number"));
                if num > 0 {
                    review_requested.insert(num);
                }
            }
        }
        let v = repo_viewer.clone().unwrap_or_default();
        recovery_contexts.push(PinRecoveryContext {
            repository: repo.clone(),
            cwd: cwd.clone(),
            fetched_at_ms: entry.fetched_at_ms,
            truncated,
            viewer: v.clone(),
            involved: involved.clone(),
            review_requested: review_requested.clone(),
        });
        for node in nodes(repository, "pullRequests") {
            if get(&node, "__typename").as_str() != Some("PullRequest") {
                continue;
            }
            items.push(pr_entry(
                &node,
                repo,
                owners,
                &v,
                &review_requested,
                &involved,
                &pin_set,
            ));
        }
        for node in nodes(repository, "issues") {
            if get(&node, "__typename").as_str() != Some("Issue") {
                continue;
            }
            items.push(issue_entry(&node, repo, owners, &v, &involved, &pin_set));
        }
    }

    if !has_gitlab_rows {
        if let Some(message) = global_snapshot_error {
            return Err(github_setup_rpc_error(&message));
        }
        if github_snapshot_count > 0 && rate_limited_empty_count == github_snapshot_count {
            let retry_at = if rate_limit_retry_at_ms > 0 {
                rate_limit_retry_at_ms
            } else {
                unix_time_ms() + GITHUB_INBOX_RATE_LIMIT_FALLBACK_PAUSE_MS
            };
            return Err(github_inbox_rate_limit_rpc_error(retry_at));
        }
    }

    let mut present_keys = HashSet::new();
    for item in &items {
        let repository = str_at(item, "repository");
        let number = non_negative(get(item, "number"));
        if number <= 0 {
            continue;
        }
        for context in get(item, "projectContexts").as_array().cloned().unwrap_or_default() {
            let project_id = str_at(&context, "projectId");
            if !project_id.is_empty() {
                present_keys.insert(project_pin_identity(project_id, repository, number));
            }
        }
    }
    let recoverable_pins = select_recoverable_pins(
        &pin_rows,
        &present_keys,
        &repository_keys_by_project,
        &recovery_contexts,
        &repo_projects,
    );
    if !recoverable_pins.is_empty() {
        let mut error_keys = HashSet::new();
        let project_for = |project_id: &str| projects.iter().find(|project| project.id == project_id);
        let mut groups: Vec<(String, i64, Vec<ProjectPin>)> = Vec::new();
        let mut group_indexes: HashMap<String, usize> = HashMap::new();
        for pin in recoverable_pins {
            let repository_key = pin.repository_key.trim().to_lowercase();
            if !recovery_contexts
                .iter()
                .any(|context| context.repository.eq_ignore_ascii_case(&repository_key))
            {
                continue;
            }
            let lookup_key = format!("{repository_key}\u{0}{}", pin.number);
            if let Some(index) = group_indexes.get(&lookup_key).copied() {
                groups[index].2.push(pin);
            } else {
                group_indexes.insert(lookup_key, groups.len());
                groups.push((repository_key, pin.number, vec![pin]));
            }
        }
        let active_group_count = groups.len().min(PULL_REQUEST_PIN_RECOVERY_LIMIT);
        for (_, _, rows) in groups.iter().skip(active_group_count) {
            for row in rows {
                if let Some(project) = project_for(&row.project_id) {
                    push_pin_recovery_error(
                        &mut errors,
                        &mut error_keys,
                        project,
                        &row.repository_key,
                        format!(
                            "Pinned item recovery was limited to {PULL_REQUEST_PIN_RECOVERY_LIMIT} items. Unpin items you no longer need to recover the rest."
                        ),
                    );
                }
            }
        }

        let mut numbers_by_repository: BTreeMap<String, Vec<i64>> = BTreeMap::new();
        for (repository_key, number, _) in groups.iter().take(active_group_count) {
            let numbers = numbers_by_repository.entry(repository_key.clone()).or_default();
            if !numbers.contains(number) {
                numbers.push(*number);
            }
        }
        for numbers in numbers_by_repository.values_mut() {
            numbers.sort_unstable();
        }
        let lookup_jobs = numbers_by_repository
            .iter()
            .filter_map(|(repository_key, numbers)| {
                recovery_contexts
                    .iter()
                    .find(|context| context.repository.eq_ignore_ascii_case(repository_key))
                    .map(|context| (repository_key.clone(), numbers.clone(), context))
            })
            .collect::<Vec<_>>();
        let mut lookups: HashMap<String, Result<HashMap<i64, PinLookup>, WsErr>> = HashMap::new();
        for chunk in lookup_jobs.chunks(3) {
            let chunk_results = std::thread::scope(|scope| {
                let handles = chunk
                    .iter()
                    .map(|(repository_key, numbers, context)| {
                        scope.spawn(move || {
                            (
                                repository_key.clone(),
                                load_repository_inbox_items(
                                    &context.repository,
                                    state,
                                    context.fetched_at_ms,
                                    &context.cwd,
                                    numbers,
                                ),
                            )
                        })
                    })
                    .collect::<Vec<_>>();
                handles
                    .into_iter()
                    .map(|handle| {
                        handle.join().unwrap_or_else(|_| {
                            (
                                String::new(),
                                Err(err("GitHub pinned item recovery worker panicked.")),
                            )
                        })
                    })
                    .collect::<Vec<_>>()
            });
            for (repository_key, result) in chunk_results {
                if !repository_key.is_empty() {
                    lookups.insert(repository_key, result);
                }
            }
        }

        if !has_gitlab_rows {
            if let Some(error) = lookups.values().find_map(|result| {
                result
                    .as_ref()
                    .err()
                    .filter(|error| is_global_github_cli_error_message(&error.0))
            }) {
                return Err(github_setup_rpc_error(&error.0));
            }
        }

        for (repository_key, number, rows) in groups.iter().take(active_group_count) {
            let Some(Ok(results)) = lookups.get(repository_key) else {
                continue;
            };
            if results.get(number).is_some_and(|lookup| matches!(lookup, PinLookup::NotFound)) {
                for row in rows {
                    if let Err(error) = set_pin_stored(&row.project_id, &row.repository_key, row.number, false) {
                        if let Some(project) = project_for(&row.project_id) {
                            push_pin_recovery_error(
                                &mut errors,
                                &mut error_keys,
                                project,
                                &row.repository_key,
                                format!("Missing pinned item cleanup failed: {error}"),
                            );
                        }
                    }
                }
            }
        }

        for (repository_key, number, rows) in groups.iter().take(active_group_count) {
            let Some(context) = recovery_contexts
                .iter()
                .find(|context| context.repository.eq_ignore_ascii_case(repository_key))
            else {
                continue;
            };
            match lookups.get(repository_key) {
                Some(Err(error)) => {
                    for row in rows {
                        if let Some(project) = project_for(&row.project_id) {
                            push_pin_recovery_error(
                                &mut errors,
                                &mut error_keys,
                                project,
                                &context.repository,
                                format!(
                                    "Pinned #{} could not be recovered: {}",
                                    row.number,
                                    summarize_inbox_error(&error.0)
                                ),
                            );
                        }
                    }
                }
                Some(Ok(results)) => {
                    let Some(PinLookup::Found(node)) = results.get(number) else {
                        continue;
                    };
                    let typename = get(node, "__typename").as_str().unwrap_or("");
                    let node_state = if typename == "PullRequest" {
                        pr_state(node)
                    } else if typename == "Issue" {
                        issue_state(node)
                    } else {
                        continue;
                    };
                    if node_state != state {
                        continue;
                    }
                    let Some(owners) = repo_projects.get(&context.repository) else {
                        continue;
                    };
                    if typename == "PullRequest" {
                        items.push(pr_entry(
                            node,
                            &context.repository,
                            owners,
                            &context.viewer,
                            &context.review_requested,
                            &context.involved,
                            &pin_set,
                        ));
                    } else {
                        items.push(issue_entry(
                            node,
                            &context.repository,
                            owners,
                            &context.viewer,
                            &context.involved,
                            &pin_set,
                        ));
                    }
                }
                None => {}
            }
        }
    }

    let sort_key = if sort == "created" {
        "createdAt"
    } else {
        "updatedAt"
    };
    items.sort_by(|a, b| {
        get(b, "isPinned")
            .as_bool()
            .unwrap_or(false)
            .cmp(&get(a, "isPinned").as_bool().unwrap_or(false))
            .then_with(|| str_at(b, sort_key).cmp(str_at(a, sort_key)))
    });


    batches.extend(gitlab_batches);
    Ok(json!({
        "viewer": viewer,
        "items": items,
        "errors": errors,
        "repositoryBatches": batches,
        "rateLimit": rate_limit.unwrap_or(Value::Null),
        "reviewRequestedCount": if state == "open" { review_requested_count } else { 0 },
        "reviewRequestedCountIncomplete": review_incomplete,
    }))
}

// ---------------------------------------------------------------------------------------------
// githubInbox.issueDetail / issueComment
// ---------------------------------------------------------------------------------------------

fn detail_error(msg: impl Into<String>) -> WsErr {
    err(msg)
}

fn issue_detail_cache_key(repository: &str, number: i64) -> String {
    format!("{}\u{0}{number}", repository.trim().to_lowercase())
}

fn issue_detail_query() -> &'static str {
    "query($owner: String!, $name: String!, $number: Int!) {\n  repository(owner: $owner, name: $name) {\n    issue(number: $number) {\n      number title url body state stateReason createdAt updatedAt closedAt\n      author { login avatarUrl url ... on User { name } }\n      assignees(first: 100) { nodes { login avatarUrl url name } }\n      labels(first: 100) { nodes { name color } }\n      comments(first: 100) {\n        totalCount pageInfo { hasNextPage }\n        nodes { id body url createdAt author { login avatarUrl url ... on User { name } } }\n      }\n    }\n  }\n}"
}

fn issue_detail(payload: &Value) -> Result<Value, WsErr> {
    let project_id = str_at(payload, "projectId");
    let number = get(payload, "number").as_i64().unwrap_or(0);
    if number <= 0 {
        return Err(detail_error("number must be a positive integer"));
    }
    let Some(project) = project_by_id(project_id) else {
        return Err(detail_error(format!(
            "Project '{project_id}' was not found."
        )));
    };
    let repo = validate_project_repository(&project, str_at(payload, "repository"))?;
    let detail_key = issue_detail_cache_key(&repo, number);
    let force_refresh = get(payload, "forceRefresh").as_bool().unwrap_or(false);
    if crate::gitlab_mrs::is_gitlab_repo(&repo) {
        if force_refresh {
            GITLAB_ISSUE_DETAIL_CACHE.invalidate(&detail_key);
        }
        let issue = GITLAB_ISSUE_DETAIL_CACHE.get(&detail_key, || {
            crate::gitlab_mrs::issue_view(&repo, number, &project.workspace_root)
                .map_err(|e| detail_error(e.0))
        })?;
        let comment_count = non_negative(get(&issue, "commentCount"));
        return Ok(json!({
            "projectId": project.id,
            "projectTitle": project.title,
            "workspaceRoot": project.workspace_root,
            "repository": repo,
            "number": number,
            "title": get(&issue, "title"),
            "url": get(&issue, "url"),
            "author": get(&issue, "author"),
            "state": get(&issue, "state"),
            "stateReason": Value::Null,
            "labels": get(&issue, "labels"),
            "assignees": get(&issue, "assignees"),
            "commentCount": comment_count,
            "createdAt": get(&issue, "createdAt"),
            "updatedAt": get(&issue, "updatedAt"),
            "closedAt": get(&issue, "closedAt"),
            "body": get(&issue, "body"),
            "comments": [],
            "commentsTruncated": comment_count > 0,
        }));
    }
    if force_refresh {
        ISSUE_DETAIL_CACHE.invalidate(&detail_key);
    }
    let (owner, name) = repo.split_once('/').unwrap_or(("", ""));
    let response = ISSUE_DETAIL_CACHE.get(&detail_key, || {
        with_github_read(|| {
            graphql(
                issue_detail_query(),
                &[
                    "-F".into(),
                    format!("owner={owner}"),
                    "-F".into(),
                    format!("name={name}"),
                    "-F".into(),
                    format!("number={number}"),
                ],
                &project.workspace_root,
            )
        })
        .map_err(detail_error)
        .and_then(|response| {
            if response.pointer("/data/repository/issue").is_none_or(Value::is_null) {
                Err(detail_error("GitHub issue lookup failed."))
            } else {
                Ok(response)
            }
        })
    })?;
    let issue = response
        .pointer("/data/repository/issue")
        .cloned()
        .unwrap_or(Value::Null);

    let state = issue_state(&issue);
    let comments_connection = get(&issue, "comments");
    let mut comments = Vec::new();
    for c in nodes(&issue, "comments") {
        comments.push(json!({
            "id": str_at(&c, "id"),
            "kind": "issue-comment",
            "author": actor(get(&c, "author")),
            "body": get(&c, "body"),
            "createdAt": get(&c, "createdAt"),
            "updatedAt": get(&c, "updatedAt"),
            "url": get(&c, "url"),
            "path": Value::Null,
            "reviewState": Value::Null,
        }));
    }
    comments.sort_by(|a, b| str_at(a, "createdAt").cmp(str_at(b, "createdAt")));
    let comment_count = non_negative(get(comments_connection, "totalCount"));
    let has_next_page = get(get(comments_connection, "pageInfo"), "hasNextPage")
        .as_bool()
        .unwrap_or(false);
    Ok(json!({
        "projectId": project.id,
        "projectTitle": project.title,
        "workspaceRoot": project.workspace_root,
        "repository": repo,
        "number": number,
        "title": get(&issue, "title"),
        "url": get(&issue, "url"),
        "author": actor(get(&issue, "author")),
        "state": state,
        "stateReason": issue_state_reason(&issue, state),
        "labels": labels(&issue),
        "assignees": inbox_actors(&issue, "assignees"),
        "commentCount": comment_count,
        "createdAt": get(&issue, "createdAt"),
        "updatedAt": get(&issue, "updatedAt"),
        "closedAt": get(&issue, "closedAt"),
        "body": get(&issue, "body").as_str().unwrap_or(""),
        "comments": comments,
        "commentsTruncated": has_next_page || (comments.len() as i64) < comment_count,
    }))
}

fn issue_comment(payload: &Value) -> Result<Value, WsErr> {
    let project_id = str_at(payload, "projectId");
    let number = get(payload, "number").as_i64().unwrap_or(0);
    if number <= 0 {
        return Err(err("number must be a positive integer"));
    }
    let body = str_at(payload, "body").trim();
    if body.is_empty() || body.chars().count() > 65_536 {
        return Err(err("body must be non-empty and at most 65536 characters"));
    }
    let Some(project) = project_by_id(project_id) else {
        return Err(err(format!("Project '{project_id}' was not found.")));
    };
    let repo = validate_project_repository(&project, str_at(payload, "repository"))?;
    if crate::gitlab_mrs::is_gitlab_repo(&repo) {
        return Err(err(
            "GitLab issues are read-only in Synara; open the issue in GitLab to comment.",
        ));
    }
    let result = gh_stdin(
        &[
            "issue".into(),
            "comment".into(),
            number.to_string(),
            "--repo".into(),
            format!("github.com/{repo}"),
            "--body-file".into(),
            "-".into(),
        ],
        body,
        &project.workspace_root,
    );
    invalidate_inbox_repository(&repo);
    let out = result.map_err(err)?;
    if out.code != 0 {
        return Err(err(summarize_error(&out.stderr)));
    }
    Ok(json!({
        "projectId": project.id,
        "repository": repo,
        "number": number,
        "workspaceRoot": project.workspace_root,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recoverable_pins_require_truncated_owned_absent_batch() {
        let project = Project {
            id: "project-a".into(),
            title: "Project A".into(),
            workspace_root: "C:\repo".into(),
        };
        let mut repo_projects = BTreeMap::new();
        repo_projects.insert("Owner/repo".to_string(), vec![&project]);
        let context = PinRecoveryContext {
            repository: "Owner/repo".into(),
            cwd: "C:\repo".into(),
            fetched_at_ms: 1,
            truncated: true,
            viewer: String::new(),
            involved: HashSet::new(),
            review_requested: HashSet::new(),
        };
        let pin = ProjectPin {
            project_id: "project-a".into(),
            repository_key: "owner/repo".into(),
            number: 42,
        };
        let repository_keys = HashMap::from([(
            "project-a".to_string(),
            HashSet::from(["owner/repo".to_string()]),
        )]);
        let selected = select_recoverable_pins(
            &[pin.clone()],
            &HashSet::new(),
            &repository_keys,
            &[context],
            &repo_projects,
        );
        assert_eq!(selected.len(), 1);

        let present = HashSet::from([project_pin_identity("project-a", "owner/repo", 42)]);
        assert!(select_recoverable_pins(
            &[pin.clone()],
            &present,
            &repository_keys,
            &[PinRecoveryContext {
                repository: "Owner/repo".into(),
                cwd: "C:\repo".into(),
                fetched_at_ms: 1,
                truncated: true,
                viewer: String::new(),
                involved: HashSet::new(),
                review_requested: HashSet::new(),
            }],
            &repo_projects,
        ).is_empty());
        assert!(select_recoverable_pins(
            &[pin],
            &HashSet::new(),
            &repository_keys,
            &[PinRecoveryContext {
                repository: "Owner/repo".into(),
                cwd: "C:\repo".into(),
                fetched_at_ms: 1,
                truncated: false,
                viewer: String::new(),
                involved: HashSet::new(),
                review_requested: HashSet::new(),
            }],
            &repo_projects,
        ).is_empty());
    }

    #[test]
    fn parses_github_api_include_headers_upstream() {
        let (status, etag) = parse_github_api_include_headers(
            "HTTP/2.0 200 OK
etag: W/\"abc\"
cache-control: private

[]",
        );
        assert_eq!(status, Some(200));
        assert_eq!(etag.as_deref(), Some("W/\"abc\""));

        let (status, etag) = parse_github_api_include_headers(
            "HTTP/2.0 304 Not Modified
ETag: W/\"def\"

",
        );
        assert_eq!(status, Some(304));
        assert_eq!(etag.as_deref(), Some("W/\"def\""));

        assert_eq!(parse_github_api_include_headers("not headers"), (None, None));
    }

    #[test]
    fn inbox_failure_backoff_doubles_and_caps_upstream() {
        assert_eq!(github_inbox_failure_backoff_ms(1), 30_000);
        assert_eq!(github_inbox_failure_backoff_ms(2), 60_000);
        assert_eq!(github_inbox_failure_backoff_ms(3), 120_000);
        assert_eq!(github_inbox_failure_backoff_ms(5), 480_000);
        assert_eq!(github_inbox_failure_backoff_ms(6), 600_000);
        assert_eq!(github_inbox_failure_backoff_ms(20), 600_000);
    }

    #[test]
    fn gitlab_rows_are_unpinned_and_uninvolved() {
        let first = Project {
            id: "p1".into(),
            title: "One".into(),
            workspace_root: "/one".into(),
        };
        let second = Project {
            id: "p2".into(),
            title: "Two".into(),
            workspace_root: "/two".into(),
        };
        let projects = [&second, &first];
        let issue = json!({
            "number": 7,
            "title": "Issue",
            "url": "https://gitlab.example.com/group/app/-/issues/7",
            "author": Value::Null,
            "state": "open",
            "labels": [],
            "assignees": [],
            "commentCount": 0,
            "createdAt": "2026-01-01T00:00:00.000Z",
            "updatedAt": "2026-01-01T00:00:00.000Z",
            "closedAt": Value::Null,
        });
        let row = gitlab_issue_entry(&issue, "gitlab.example.com/group/app", &projects);
        assert_eq!(row["isPinned"], false);
        assert_eq!(row["viewerInvolvement"]["involved"], false);
        assert_eq!(row["projectId"], "p1");
        assert_eq!(row["projectContexts"].as_array().unwrap().len(), 2);
        assert_eq!(row["projectContexts"][0]["projectId"], "p1");
        assert_eq!(row["projectContexts"][1]["projectId"], "p2");
        assert!(row["projectContexts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|context| context["isPinned"] == false));
    }

    #[test]
    fn inbox_rows_use_upstream_project_context_order_and_branch_preference() {
        let alpha = Project {
            id: "p-alpha".into(),
            title: "alpha".into(),
            workspace_root: "/alpha".into(),
        };
        let branch = Project {
            id: "p-branch".into(),
            title: "z-feature".into(),
            workspace_root: "/branch".into(),
        };
        let projects = [&branch, &alpha];
        let no_pins: HashSet<(String, String, i64)> = HashSet::new();
        let no_numbers: HashSet<i64> = HashSet::new();

        let issue = json!({"number": 7, "title": "Issue", "state": "OPEN"});
        let issue_row = issue_entry(
            &issue,
            "owner/repo",
            &projects,
            "",
            &no_numbers,
            &no_pins,
        );
        assert_eq!(issue_row["projectId"], "p-alpha");
        assert_eq!(issue_row["projectContexts"][0]["projectId"], "p-alpha");
        assert_eq!(issue_row["projectContexts"][1]["projectId"], "p-branch");

        let pr = json!({"number": 8, "title": "PR", "headRefName": "z-feature"});
        let pr_row = pr_entry(
            &pr,
            "owner/repo",
            &projects,
            "",
            &no_numbers,
            &no_numbers,
            &no_pins,
        );
        assert_eq!(pr_row["projectId"], "p-branch");
        assert_eq!(pr_row["projectTitle"], "z-feature");
        assert_eq!(pr_row["projectContexts"][0]["projectId"], "p-alpha");
        assert_eq!(pr_row["projectContexts"][1]["projectId"], "p-branch");

        assert_eq!(localeish_compare("feature-1", "Project One"), std::cmp::Ordering::Less);
        assert_eq!(localeish_compare("a", "A"), std::cmp::Ordering::Less);
    }

    #[test]
    fn github_rate_limit_detection_matches_upstream_phrases() {
        assert!(is_github_rate_limit_message(
            "gh: API rate limit exceeded for user ID 1. (HTTP 403)"
        ));
        assert!(is_github_rate_limit_message("secondary rate limit"));
        assert!(is_github_rate_limit_message("HTTP 429 too many requests"));
        assert!(!is_github_rate_limit_message(
            "query selects rateLimit but succeeded"
        ));
        assert!(!is_github_rate_limit_message("pull request not found"));
    }

    #[test]
    fn github_cli_error_normalization_matches_upstream_shapes() {
        let args = ["pr".to_string(), "view".to_string(), "7".to_string()];
        let output = |stderr: &str| GhOutput {
            code: 1,
            stdout: String::new(),
            stderr: stderr.to_string(),
            stdout_truncated: false,
            stderr_truncated: false,
            timed_out: false,
        };
        assert_eq!(
            normalize_gh_exit_error(&args, &output("gh: not logged in")),
            "GitHub CLI failed in execute: GitHub CLI is not authenticated. Run `gh auth login` and retry."
        );
        assert_eq!(
            normalize_gh_exit_error(&args, &output("API rate limit exceeded")),
            format!("GitHub CLI failed in execute: {GITHUB_RATE_LIMIT_MESSAGE}")
        );
        assert_eq!(
            normalize_gh_exit_error(&args, &output("pull request not found")),
            "GitHub CLI failed in execute: Pull request not found. Check the PR number or URL and try again."
        );
        assert_eq!(
            normalize_gh_exit_error(&args, &output("merge conflict")),
            "GitHub CLI failed in execute: GitHub CLI command failed: gh pr view 7 failed (code=1, signal=null). merge conflict"
        );
        assert_eq!(
            normalize_gh_spawn_error(&args, "program not found"),
            "GitHub CLI failed in execute: GitHub CLI (`gh`) is required but not available on PATH."
        );
        assert_eq!(
            normalize_gh_spawn_error(&args, "permission denied"),
            "GitHub CLI failed in execute: GitHub CLI command failed: Failed to run gh pr view 7: permission denied"
        );
        assert_eq!(
            normalize_gh_timeout_error(&args),
            "GitHub CLI failed in execute: GitHub CLI command failed: gh pr view 7 timed out."
        );
        assert_eq!(
            normalize_gh_timeout_output_error(&args, "partial stderr"),
            "GitHub CLI failed in execute: GitHub CLI command failed: gh pr view 7 timed out. partial stderr"
        );
        assert_eq!(
            normalize_gh_command_error(
                &args,
                &crate::process_command::CliCommandError::Run(
                    "gh pr view 7 exceeded stdout buffer limit (16000 bytes).".to_string(),
                ),
            ),
            "GitHub CLI failed in execute: GitHub CLI command failed: gh pr view 7 exceeded stdout buffer limit (16000 bytes)."
        );
    }

    #[test]
    fn github_read_gate_allows_at_most_six_concurrent_reads() {
        let active = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_active = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut threads = Vec::new();
        for _ in 0..10 {
            let active = active.clone();
            let max_active = max_active.clone();
            threads.push(std::thread::spawn(move || {
                with_github_read(|| {
                    let current = active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    max_active.fetch_max(current, std::sync::atomic::Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    Ok::<_, String>(())
                })
                .expect("read gate operation");
            }));
        }
        for thread in threads {
            thread.join().expect("read gate thread");
        }
        assert!(max_active.load(std::sync::atomic::Ordering::SeqCst) <= GITHUB_READ_SLOTS);
    }

    #[test]
    fn github_read_gate_fails_every_queued_read_once_paused() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{mpsc, Arc, Condvar, Mutex};

        let gate = Arc::new(GitHubReadGate::new());
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let started = Arc::new(AtomicUsize::new(0));
        let ran = Arc::new(AtomicUsize::new(0));

        // Occupy every slot so the next reads queue instead of running.
        let holders: Vec<_> = (0..GITHUB_READ_SLOTS)
            .map(|_| {
                let gate = gate.clone();
                let release = release.clone();
                let started = started.clone();
                std::thread::spawn(move || {
                    gate.with_read(|| {
                        started.fetch_add(1, Ordering::SeqCst);
                        let (lock, condvar) = &*release;
                        let mut done = lock.lock().unwrap();
                        while !*done {
                            done = condvar.wait(done).unwrap();
                        }
                        Ok::<(), String>(())
                    })
                    .expect("holder read");
                })
            })
            .collect();
        while started.load(Ordering::SeqCst) < GITHUB_READ_SLOTS {
            std::thread::yield_now();
        }

        // Well over the slot count, so a pause must refuse the entire tail.
        let total_waiters = GITHUB_READ_SLOTS * 3;
        let (tx, rx) = mpsc::channel();
        let waiters: Vec<_> = (0..total_waiters)
            .map(|_| {
                let gate = gate.clone();
                let ran = ran.clone();
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let outcome = gate.with_read(|| {
                        ran.fetch_add(1, Ordering::SeqCst);
                        Ok::<(), String>(())
                    });
                    let _ = tx.send(outcome.is_err());
                })
            })
            .collect();
        drop(tx);

        // Let the waiters settle into the queue, then trip the limit and free
        // the slots. Each queued read must resolve as rate-limited.
        std::thread::sleep(std::time::Duration::from_millis(100));
        gate.note_failure(&format!(
            "GitHub CLI failed in withRead: {GITHUB_RATE_LIMIT_MESSAGE}"
        ));
        {
            let (lock, condvar) = &*release;
            *lock.lock().unwrap() = true;
            condvar.notify_all();
        }

        let mut refused = 0;
        for index in 0..total_waiters {
            match rx.recv_timeout(std::time::Duration::from_secs(5)) {
                Ok(true) => refused += 1,
                Ok(false) => panic!("queued read {index} ran while the gate was paused"),
                Err(_) => panic!("queued read {index} never resolved: the pause stranded waiters"),
            }
        }
        assert_eq!(refused, total_waiters);
        assert_eq!(
            ran.load(Ordering::SeqCst),
            0,
            "no queued read should run while paused"
        );

        for holder in holders {
            holder.join().expect("holder thread");
        }
        for waiter in waiters {
            waiter.join().expect("waiter thread");
        }
    }

}

#[allow(dead_code)]
fn _unused() -> PathBuf {
    PathBuf::new()
}
