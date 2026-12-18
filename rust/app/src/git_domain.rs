//! Native `git.*` WS-RPC domain. Every method is cwd-scoped and backed by the
//! `git` CLI (`git -C <cwd> ...`), matching the `packages/contracts/src/git.ts`
//! result schemas. Methods needing `gh`, streams, or the orchestration store
//! (resolvePullRequest, pullRequestSnapshot, preparePullRequestThread,
//! handoffThread, runStackedAction, summarizeDiff) still relay upstream.

use serde_json::{Value, json};
use std::process::Command;
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

use crate::todo::WsErr;

pub(crate) fn err(message: impl Into<String>) -> WsErr {
    WsErr(message.into(), None)
}

/// Patch payloads are capped so a huge diff cannot pin the socket; the client
/// renders `truncated` instead of the tail.
const DIFF_MAX_BYTES: usize = 1_000_000;
const READ_FILE_MAX_BYTES: usize = 1_000_000;
/// `git diff <empty-tree>` base for repos with no commits / no merge base.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

const HANDLED: &[&str] = &[
    "git.status",
    "git.githubRepository",
    "git.summarizeDiff",
    "git.readWorkingTreeDiff",
    "git.blameLine",
    "git.readFileAtRev",
    "git.workingTreeDiffStats",
    "git.listBranches",
    "git.listRecentCommits",
    "git.listCommitHistory",
    "git.readCommitDiff",
    "git.stashInfo",
    "git.pull",
    "git.init",
    "git.stageFiles",
    "git.unstageFiles",
    "git.checkout",
    "git.createBranch",
    "git.stashAndCheckout",
    "git.stashDrop",
    "git.removeIndexLock",
    "git.createWorktree",
    "git.createDetachedWorktree",
    "git.removeWorktree",
];

pub fn handles(tag: &str) -> bool {
    HANDLED.contains(&tag)
}

pub(crate) fn cwd_of(payload: &Value) -> Result<String, WsErr> {
    payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err("`cwd` is required"))
}

pub(crate) fn str_arg<'a>(payload: &'a Value, key: &str) -> Result<&'a str, WsErr> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err(format!("`{key}` is required")))
}

fn rev_ok(rev: &str) -> bool {
    !rev.is_empty() && rev.len() <= 256 && !rev.starts_with('-')
}

pub(crate) fn run(cwd: &str, args: &[&str]) -> Result<std::process::Output, WsErr> {
    let _admission = crate::git_command_admission::acquire("git", cwd, args, false)?;
    Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .map_err(|e| err(format!("failed to spawn git: {e}")))
}

const MAX_QUEUED_REPOSITORY_MUTATIONS: usize = 64;

#[derive(Default)]
struct RepositoryMutationState {
    active: bool,
    count: usize,
    next_ticket: u64,
    serving_ticket: u64,
}

struct RepositoryMutationQueue {
    state: Mutex<RepositoryMutationState>,
    condvar: Condvar,
}

fn mutation_lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

static REPOSITORY_MUTATION_QUEUES: OnceLock<
    Mutex<std::collections::HashMap<String, std::sync::Arc<RepositoryMutationQueue>>>,
> = OnceLock::new();

fn repository_mutation_queues(
) -> &'static Mutex<std::collections::HashMap<String, std::sync::Arc<RepositoryMutationQueue>>> {
    REPOSITORY_MUTATION_QUEUES.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

fn canonicalize_path_string(path: &std::path::Path) -> Option<String> {
    std::fs::canonicalize(path)
        .ok()
        .map(|path| path.to_string_lossy().to_string())
}

fn resolve_repository_mutation_key(cwd: &str) -> String {
    let common_dir = run(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .ok()
    .filter(|output| output.status.success())
    .and_then(|output| {
        let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (!raw.is_empty()).then_some(raw)
    });
    if let Some(common_dir) = common_dir {
        let raw_path = std::path::PathBuf::from(&common_dir);
        let candidate = if raw_path.is_absolute() {
            raw_path
        } else {
            std::path::Path::new(cwd).join(raw_path)
        };
        if let Some(real) = canonicalize_path_string(&candidate) {
            return real;
        }
    }
    canonicalize_path_string(std::path::Path::new(cwd)).unwrap_or_else(|| cwd.to_string())
}

pub(crate) struct RepositoryMutationPermit {
    key: String,
    queue: std::sync::Arc<RepositoryMutationQueue>,
}

impl Drop for RepositoryMutationPermit {
    fn drop(&mut self) {
        let mut queues = mutation_lock(repository_mutation_queues());
        let mut state = mutation_lock(&self.queue.state);
        state.active = false;
        state.serving_ticket += 1;
        state.count = state.count.saturating_sub(1);
        if state.count == 0 {
            queues.remove(&self.key);
        }
        drop(state);
        drop(queues);
        self.queue.condvar.notify_all();
    }
}

#[cfg(test)]
fn repository_mutation_count_for_test(key: &str) -> Option<usize> {
    let queues = mutation_lock(repository_mutation_queues());
    let queue = queues.get(key)?.clone();
    let state = mutation_lock(&queue.state);
    Some(state.count)
}

/// Serializes repository mutations by the realpath of the shared git common
/// directory, so linked worktrees contend for the same upstream mutation slot.
pub(crate) fn acquire_repository_mutation(cwd: &str) -> Result<RepositoryMutationPermit, WsErr> {
    let key = resolve_repository_mutation_key(cwd);
    let (queue, ticket) = {
        let mut queues = mutation_lock(repository_mutation_queues());
        let queue = queues
            .entry(key.clone())
            .or_insert_with(|| {
                std::sync::Arc::new(RepositoryMutationQueue {
                    state: Mutex::new(RepositoryMutationState::default()),
                    condvar: Condvar::new(),
                })
            })
            .clone();
        let mut state = mutation_lock(&queue.state);
        if state.count >= MAX_QUEUED_REPOSITORY_MUTATIONS {
            return Err(err(format!(
                "Git command failed in GitCore.withMutation: repository mutation queue ({cwd}) - Repository mutation queue is full."
            )));
        }
        state.count += 1;
        let ticket = state.next_ticket;
        state.next_ticket += 1;
        drop(state);
        (queue, ticket)
    };

    let mut state = mutation_lock(&queue.state);
    while state.active || state.serving_ticket != ticket {
        state = queue
            .condvar
            .wait(state)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
    state.active = true;
    drop(state);
    Ok(RepositoryMutationPermit { key, queue })
}

pub(crate) fn stdout(cwd: &str, args: &[&str], what: &str) -> Result<String, WsErr> {
    let out = run(cwd, args)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(err(format!(
            "{what}: {}",
            stderr.trim().lines().next().unwrap_or("git failed")
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

pub(crate) fn ok(cwd: &str, args: &[&str]) -> bool {
    run(cwd, args).map(|o| o.status.success()).unwrap_or(false)
}

pub(crate) fn require_repo(cwd: &str) -> Result<(), WsErr> {
    if ok(cwd, &["rev-parse", "--is-inside-work-tree"]) {
        Ok(())
    } else {
        Err(err(format!("`{cwd}` is not a git repository")))
    }
}

pub(crate) fn current_branch(cwd: &str) -> Option<String> {
    let b = stdout(cwd, &["branch", "--show-current"], "git").ok()?;
    let b = b.trim();
    (!b.is_empty()).then(|| b.to_string())
}

pub(crate) fn upstream_branch(cwd: &str) -> Option<String> {
    let u = stdout(cwd, &["rev-parse", "--abbrev-ref", "@{upstream}"], "git").ok()?;
    let u = u.trim();
    (!u.is_empty()).then(|| u.to_string())
}

fn has_head(cwd: &str) -> bool {
    ok(cwd, &["rev-parse", "--verify", "-q", "HEAD"])
}

#[derive(Default)]
pub(crate) struct ParsedGitStatusPorcelain {
    pub(crate) branch: Option<String>,
    pub(crate) upstream_ref: Option<String>,
    pub(crate) ahead_count: u64,
    pub(crate) behind_count: u64,
    pub(crate) has_working_tree_changes: bool,
    has_tracked_deletion: bool,
    has_untracked_directory: bool,
    changed_files_without_numstat: std::collections::HashSet<String>,
    untracked_files_without_numstat: std::collections::HashSet<String>,
}

fn parse_branch_ab(value: &str) -> Option<(u64, u64)> {
    let trimmed = value.strip_prefix('+')?;
    let (ahead, behind) = trimmed.split_once(" -")?;
    Some((ahead.parse().ok()?, behind.parse().ok()?))
}

fn porcelain_path_after_fields(record: &str, field_count: usize) -> Option<String> {
    let mut offset = 0usize;
    for _ in 0..field_count {
        offset = record[offset..].find(' ').map(|index| offset + index + 1)?;
    }
    let path = &record[offset..];
    (!path.is_empty()).then(|| path.to_string())
}

pub(crate) fn parse_git_status_porcelain(output: &str) -> ParsedGitStatusPorcelain {
    let mut parsed = ParsedGitStatusPorcelain::default();
    let records: Vec<&str> = output.split('\0').collect();
    let mut index = 0usize;
    while index < records.len() {
        let record = records[index];
        index += 1;
        if record.is_empty() {
            continue;
        }
        if let Some(value) = record.strip_prefix("# branch.head ") {
            let value = value.trim();
            if !value.starts_with('(') && !value.is_empty() {
                parsed.branch = Some(value.to_string());
            }
            continue;
        }
        if let Some(value) = record.strip_prefix("# branch.upstream ") {
            let value = value.trim();
            if !value.is_empty() {
                parsed.upstream_ref = Some(value.to_string());
            }
            continue;
        }
        if let Some(value) = record.strip_prefix("# branch.ab ") {
            if let Some((ahead, behind)) = parse_branch_ab(value.trim()) {
                parsed.ahead_count = ahead;
                parsed.behind_count = behind;
            }
            continue;
        }
        if record.starts_with("# ") {
            continue;
        }

        parsed.has_working_tree_changes = true;
        let status_code = if record.starts_with("1 ") || record.starts_with("2 ") {
            record.get(2..4).unwrap_or("")
        } else {
            ""
        };
        if status_code.contains('D') {
            parsed.has_tracked_deletion = true;
        }
        let path = if record.starts_with("? ") || record.starts_with("! ") {
            record.get(2..).filter(|path| !path.is_empty()).map(str::to_string)
        } else if record.starts_with("1 ") {
            porcelain_path_after_fields(record, 8)
        } else if record.starts_with("2 ") {
            porcelain_path_after_fields(record, 9)
        } else if record.starts_with("u ") {
            porcelain_path_after_fields(record, 10)
        } else {
            None
        };
        if record.starts_with("2 ") {
            index += 1;
        }
        let Some(path) = path else {
            continue;
        };
        parsed.changed_files_without_numstat.insert(path.clone());
        if record.starts_with("? ") {
            if path.ends_with('/') {
                parsed.has_untracked_directory = true;
            }
            parsed.untracked_files_without_numstat.insert(path);
        }
    }
    parsed
}

fn normalize_configured_merge_branch(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.strip_prefix("refs/heads/").unwrap_or(trimmed);
    (!normalized.is_empty()).then(|| normalized.to_string())
}

fn git_config_value(cwd: &str, key: &str) -> Option<String> {
    let output = run(cwd, &["config", "--get", key]).ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!value.is_empty()).then_some(value)
}

fn count_text_file_lines(contents: &[u8]) -> u64 {
    if contents.is_empty() || contents.contains(&0) {
        return 0;
    }
    let line_feeds = contents.iter().filter(|byte| **byte == 10).count() as u64;
    if contents.last() == Some(&10) {
        line_feeds
    } else {
        line_feeds + 1
    }
}

const STATUS_UPSTREAM_REFRESH_CACHE_CAPACITY: usize = 2_048;
const STATUS_UPSTREAM_REFRESH_SUCCESS_MS: u64 = 15_000;
const STATUS_UPSTREAM_REFRESH_SKIPPED_MS: u64 = 1_000;
const STATUS_UPSTREAM_REFRESH_FAILURE_BASE_MS: u64 = 30_000;
const STATUS_UPSTREAM_REFRESH_FAILURE_MAX_MS: u64 = 300_000;
const STATUS_UPSTREAM_REFRESH_TIMEOUT_MS: u64 = 15_000;

#[derive(Clone, PartialEq, Eq, Hash)]
struct StatusUpstreamRefreshKey {
    cwd: String,
    upstream_ref: String,
    remote_name: String,
    upstream_branch: String,
}

#[derive(Default)]
struct StatusUpstreamRefreshState {
    entries: std::collections::HashMap<StatusUpstreamRefreshKey, std::time::Instant>,
    entry_order: std::collections::VecDeque<StatusUpstreamRefreshKey>,
    failures: std::collections::HashMap<StatusUpstreamRefreshKey, u32>,
    failure_order: std::collections::VecDeque<StatusUpstreamRefreshKey>,
    in_progress: std::collections::HashSet<StatusUpstreamRefreshKey>,
}

static STATUS_UPSTREAM_REFRESH_STATE: std::sync::LazyLock<std::sync::Mutex<StatusUpstreamRefreshState>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(StatusUpstreamRefreshState::default()));

fn remove_refresh_key(
    queue: &mut std::collections::VecDeque<StatusUpstreamRefreshKey>,
    key: &StatusUpstreamRefreshKey,
) {
    if let Some(position) = queue.iter().position(|candidate| candidate == key) {
        queue.remove(position);
    }
}

fn insert_refresh_entry(
    state: &mut StatusUpstreamRefreshState,
    key: StatusUpstreamRefreshKey,
    ttl: std::time::Duration,
) {
    remove_refresh_key(&mut state.entry_order, &key);
    state.entry_order.push_back(key.clone());
    state.entries.insert(key, std::time::Instant::now() + ttl);
    while state.entries.len() > STATUS_UPSTREAM_REFRESH_CACHE_CAPACITY {
        let Some(oldest) = state.entry_order.pop_front() else {
            break;
        };
        state.entries.remove(&oldest);
    }
}

fn record_refresh_failure(state: &mut StatusUpstreamRefreshState, key: &StatusUpstreamRefreshKey) -> u32 {
    let failures = state.failures.get(key).copied().unwrap_or(0);
    remove_refresh_key(&mut state.failure_order, key);
    state.failure_order.push_back(key.clone());
    state.failures.insert(key.clone(), (failures + 1).min(5));
    while state.failures.len() > STATUS_UPSTREAM_REFRESH_CACHE_CAPACITY {
        let Some(oldest) = state.failure_order.pop_front() else {
            break;
        };
        state.failures.remove(&oldest);
    }
    failures
}

fn clear_refresh_failure(state: &mut StatusUpstreamRefreshState, key: &StatusUpstreamRefreshKey) {
    state.failures.remove(key);
    remove_refresh_key(&mut state.failure_order, key);
}

fn resolve_current_upstream_for_status(cwd: &str) -> Option<(String, String, String)> {
    let output = run(
        cwd,
        &[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ],
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let upstream_ref = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if upstream_ref.is_empty() || upstream_ref == "@{upstream}" {
        return None;
    }
    let (remote_name, upstream_branch) = upstream_ref.split_once('/')?;
    if remote_name.is_empty() || upstream_branch.is_empty() {
        return None;
    }
    let remote_name = remote_name.to_string();
    let upstream_branch = upstream_branch.to_string();
    Some((upstream_ref, remote_name, upstream_branch))
}

fn run_git_with_timeout(
    cwd: &str,
    args: &[String],
    env: &[(&str, &str)],
    timeout: std::time::Duration,
) -> Result<std::process::Output, ()> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn().map_err(|_| ())?;
    let mut stdout_pipe = child.stdout.take().ok_or(())?;
    let mut stderr_pipe = child.stderr.take().ok_or(())?;
    let stdout_reader = std::thread::spawn(move || {
        let mut output = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stdout_pipe, &mut output);
        output
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut output = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stderr_pipe, &mut output);
        output
    });
    let started = std::time::Instant::now();
    let timed_out = loop {
        match child.try_wait() {
            Ok(Some(_)) => break false,
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    break true;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(_) => break false,
        }
    };
    let status = match child.try_wait() {
        Ok(Some(status)) => status,
        _ => child.wait().map_err(|_| ())?,
    };
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    if timed_out {
        return Err(());
    }
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

fn fetch_upstream_ref_for_status(key: &StatusUpstreamRefreshKey) -> bool {
    let refspec = format!(
        "+refs/heads/{}:refs/remotes/{}",
        key.upstream_branch, key.upstream_ref
    );
    let args = vec![
        "fetch".to_string(),
        "--quiet".to_string(),
        "--no-tags".to_string(),
        "--no-write-fetch-head".to_string(),
        key.remote_name.clone(),
        refspec,
    ];
    let Ok(Some(_admission)) = crate::git_command_admission::try_acquire(
        "GitCore.fetchUpstreamRefForStatus",
        &key.cwd,
        &args,
        false,
    ) else {
        return false;
    };
    run_git_with_timeout(
        &key.cwd,
        &args,
        &[("GIT_TERMINAL_PROMPT", "0")],
        std::time::Duration::from_millis(STATUS_UPSTREAM_REFRESH_TIMEOUT_MS),
    )
    .map(|output| output.status.success())
    .unwrap_or(false)
}

pub(crate) fn schedule_status_upstream_refresh(cwd: &str) {
    let Some((upstream_ref, remote_name, upstream_branch)) = resolve_current_upstream_for_status(cwd) else {
        return;
    };
    let key = StatusUpstreamRefreshKey {
        cwd: cwd.to_string(),
        upstream_ref,
        remote_name,
        upstream_branch,
    };
    let mut state = match STATUS_UPSTREAM_REFRESH_STATE.lock() {
        Ok(state) => state,
        Err(_) => return,
    };
    if state.in_progress.contains(&key) {
        return;
    }
    if state
        .entries
        .get(&key)
        .is_some_and(|expires| *expires > std::time::Instant::now())
    {
        return;
    }
    state.in_progress.insert(key.clone());
    drop(state);
    let thread_key = key.clone();
    if std::thread::Builder::new().spawn(move || {
        let refreshed = fetch_upstream_ref_for_status(&thread_key);
        if let Ok(mut state) = STATUS_UPSTREAM_REFRESH_STATE.lock() {
            state.in_progress.remove(&thread_key);
            if refreshed {
                clear_refresh_failure(&mut state, &thread_key);
                insert_refresh_entry(
                    &mut state,
                    thread_key,
                    std::time::Duration::from_millis(STATUS_UPSTREAM_REFRESH_SUCCESS_MS),
                );
            } else {
                let failures = record_refresh_failure(&mut state, &thread_key);
                let exponent = failures.min(5);
                let ttl_ms = STATUS_UPSTREAM_REFRESH_FAILURE_BASE_MS
                    .saturating_mul(1u64 << exponent)
                    .min(STATUS_UPSTREAM_REFRESH_FAILURE_MAX_MS);
                insert_refresh_entry(
                    &mut state,
                    thread_key,
                    std::time::Duration::from_millis(ttl_ms),
                );
            }
        }
    })
    .is_err()
    {
        if let Ok(mut state) = STATUS_UPSTREAM_REFRESH_STATE.lock() {
            state.in_progress.remove(&key);
            insert_refresh_entry(
                &mut state,
                key,
                std::time::Duration::from_millis(STATUS_UPSTREAM_REFRESH_SKIPPED_MS),
            );
        }
    }
}

fn empty_git_status() -> Value {
    json!({
        "branch": Value::Null,
        "hasWorkingTreeChanges": false,
        "workingTree": {"files": [], "insertions": 0, "deletions": 0},
        "hasUpstream": false,
        "upstreamBranch": Value::Null,
        "configuredPrBaseBranch": Value::Null,
        "aheadCount": 0,
        "behindCount": 0,
        "pr": Value::Null,
    })
}

fn summarize_numstat_rows_z(outputs: &[Vec<u8>]) -> Vec<(String, u64, u64)> {
    let mut by_path: std::collections::HashMap<String, (u64, u64)> = std::collections::HashMap::new();
    for output in outputs {
        for (path, insertions, deletions) in parse_numstat_entries_z(output) {
            let entry = by_path.entry(path).or_insert((0, 0));
            entry.0 += insertions;
            entry.1 += deletions;
        }
    }
    let mut rows: Vec<(String, u64, u64)> = by_path
        .into_iter()
        .map(|(path, (insertions, deletions))| (path, insertions, deletions))
        .collect();
    rows.sort_by(|left, right| left.0.cmp(&right.0));
    rows
}

pub(super) struct TempStatusIndexGuard {
    temp_index_dir: std::path::PathBuf,
}

impl Drop for TempStatusIndexGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.temp_index_dir);
    }
}

impl TempStatusIndexGuard {
    pub(super) fn path(&self) -> std::path::PathBuf {
        self.temp_index_dir.join("index")
    }
}

pub(super) fn copy_git_index(cwd: &str) -> Result<TempStatusIndexGuard, WsErr> {
    let index_path_raw = stdout(cwd, &["rev-parse", "--git-path", "index"], "git")?;
    let index_path_raw = index_path_raw.trim();
    if index_path_raw.is_empty() {
        return Err(err("Git index path is unavailable."));
    }
    let temp_index_dir = std::env::temp_dir().join(format!(
        "synara-git-index-{}", crate::os_random::uuid_v4()
    ));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&temp_index_dir).map_err(|e| err(format!("Git index: {e}")))?;
    let guard = TempStatusIndexGuard { temp_index_dir };
    let source_index = std::path::Path::new(cwd).join(index_path_raw);
    if let Err(error) = std::fs::copy(source_index, guard.path()) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(err(format!("Git index: {error}")));
        }
    }
    Ok(guard)
}

fn read_move_aware_working_tree_rows(cwd: &str) -> Option<Vec<(String, u64, u64)>> {
    let guard = copy_git_index(cwd).ok()?;
    let temp_index_path = guard.path();
    let index_value = temp_index_path.to_string_lossy().to_string();
    let env = [("GIT_INDEX_FILE", index_value.as_str())];
    let add = run_with_env(cwd, &["add", "-A", "--", ":/"], &env).ok()?;
    if !add.status.success() {
        return None;
    }
    let numstat = run_with_env(
        cwd,
        &["diff", "--cached", "--numstat", "-z", "--find-renames"],
        &env,
    )
    .ok()?;
    Some(summarize_numstat_rows_z(&[numstat.stdout]))
}

fn git_status(cwd: &str) -> Result<Value, WsErr> {
    let inside = run(cwd, &["rev-parse", "--is-inside-work-tree"])?;
    if !inside.status.success() || String::from_utf8_lossy(&inside.stdout).trim() != "true" {
        return Ok(empty_git_status());
    }
    schedule_status_upstream_refresh(cwd);
    let status = run(
        cwd,
        &["status", "--porcelain=2", "--branch", "-z"],
    )?;
    if !status.status.success() {
        let stderr = String::from_utf8_lossy(&status.stderr).trim().to_string();
        return Err(err(if stderr.is_empty() {
            "git status failed".to_string()
        } else {
            stderr
        }));
    }
    let parsed = parse_git_status_porcelain(&String::from_utf8_lossy(&status.stdout));
    let branch = parsed.branch.clone();
    let upstream_ref = parsed.upstream_ref.clone();
    let upstream_branch = match (branch.as_deref(), upstream_ref.as_deref()) {
        (Some(branch), Some(_)) => git_config_value(cwd, &format!("branch.{branch}.merge"))
            .as_deref()
            .and_then(normalize_configured_merge_branch),
        _ => None,
    };
    let configured_pr_base = branch
        .as_deref()
        .and_then(|branch| git_config_value(cwd, &format!("branch.{branch}.gh-merge-base")));
    let (ahead, behind) = if upstream_ref.is_some() {
        (parsed.ahead_count, parsed.behind_count)
    } else if let Some(branch) = branch.as_deref() {
        (
            crate::git_pr::compute_ahead_count_against_base(cwd, branch).max(0) as u64,
            0,
        )
    } else {
        (0, 0)
    };

    let mut files = Vec::new();
    let mut insertions = 0u64;
    let mut deletions = 0u64;
    let needs_move_aware_check = parsed.has_working_tree_changes
        && !parsed.untracked_files_without_numstat.is_empty()
        && (parsed.has_tracked_deletion || parsed.has_untracked_directory);
    let move_aware_rows = if needs_move_aware_check {
        read_move_aware_working_tree_rows(cwd)
    } else {
        None
    };
    if let Some(rows) = move_aware_rows {
        for (path, file_insertions, file_deletions) in rows {
            insertions += file_insertions;
            deletions += file_deletions;
            files.push((path, file_insertions, file_deletions));
        }
    } else if parsed.has_working_tree_changes {
        let unstaged = tracked_numstat(cwd, &["diff", "--numstat", "-z"], &[])?;
        let staged = tracked_numstat(cwd, &["diff", "--cached", "--numstat", "-z"], &[])?;
        let rows = summarize_numstat_rows_z(&[staged, unstaged]);
        let mut numstat_file_paths = std::collections::HashSet::new();
        for (path, file_insertions, file_deletions) in &rows {
            numstat_file_paths.insert(path.clone());
            files.push((path.clone(), *file_insertions, *file_deletions));
            insertions += *file_insertions;
            deletions += *file_deletions;
        }
        let mut added_without_numstat = Vec::new();
        for path in &parsed.changed_files_without_numstat {
            if numstat_file_paths.contains(path) {
                continue;
            }
            let file_insertions = if parsed.untracked_files_without_numstat.contains(path) {
                std::fs::read(std::path::Path::new(cwd).join(path))
                    .map(|contents| count_text_file_lines(&contents))
                    .unwrap_or(0)
            } else {
                0
            };
            added_without_numstat.push((path.clone(), file_insertions, 0));
        }
        for (path, file_insertions, file_deletions) in &added_without_numstat {
            files.push((path.clone(), *file_insertions, *file_deletions));
            insertions += *file_insertions;
            deletions += *file_deletions;
        }
        files.sort_by(|left, right| left.0.cmp(&right.0));
    }

    let file_values: Vec<Value> = files
        .into_iter()
        .map(|(path, file_insertions, file_deletions)| {
            json!({"path": path, "insertions": file_insertions, "deletions": file_deletions})
        })
        .collect();
    Ok(json!({
        "branch": branch,
        "hasWorkingTreeChanges": parsed.has_working_tree_changes,
        "workingTree": {
            "files": file_values,
            "insertions": insertions,
            "deletions": deletions,
        },
        "hasUpstream": upstream_ref.is_some(),
        "upstreamBranch": upstream_branch,
        "configuredPrBaseBranch": configured_pr_base,
        "aheadCount": ahead,
        "behindCount": behind,
        "pr": branch.as_deref().and_then(|branch| {
            crate::git_pr::status_pull_request_for_branch(cwd, branch, upstream_ref.as_deref())
        }),
    }))
}

/// `resolveGitHubRepository`: configured remotes in upstream preference order
/// (branch remote, `remote.pushDefault`, `origin`, then sorted names), expanding
/// `url.*.insteadOf` aliases and keeping the first occurrence per repository.
fn github_repository(cwd: &str) -> Result<Value, WsErr> {
    require_repo(cwd)?;
    let repositories: Vec<Value> = crate::pull_requests::resolve_repositories(cwd)?
        .into_iter()
        .map(|name_with_owner| {
            json!({
                "nameWithOwner": name_with_owner,
                "url": format!("https://github.com/{name_with_owner}"),
            })
        })
        .collect();
    Ok(json!({
        "repository": repositories.first().cloned().unwrap_or(Value::Null),
        "repositories": repositories,
    }))
}

const BRANCH_DIFF_MAX_BYTES: usize = 10_000_000;

fn truncate_utf8_prefix_bytes(bytes: &[u8], max_bytes: usize) -> &[u8] {
    if bytes.len() <= max_bytes {
        return bytes;
    }
    let mut end = max_bytes;
    while end > 0 && (bytes.get(end).copied().unwrap_or(0) & 0xc0) == 0x80 {
        end -= 1;
    }
    &bytes[..end]
}

struct PatchAccumulator {
    chunks: Vec<Vec<u8>>,
    bytes: usize,
    truncated: bool,
    ends_with_newline: bool,
}

impl PatchAccumulator {
    fn new() -> Self {
        Self {
            chunks: Vec::new(),
            bytes: 0,
            truncated: false,
            ends_with_newline: false,
        }
    }

    fn append(&mut self, segment: &[u8], segment_truncated: bool, max_output_bytes: usize) {
        if self.truncated {
            return;
        }
        if segment.is_empty() {
            self.truncated = segment_truncated;
            return;
        }
        if self.bytes > 0 && !self.ends_with_newline {
            if self.bytes >= max_output_bytes {
                self.truncated = true;
                return;
            }
            self.chunks.push(b"\n".to_vec());
            self.bytes += 1;
            self.ends_with_newline = true;
        }
        let remaining = max_output_bytes.saturating_sub(self.bytes);
        let retained = truncate_utf8_prefix_bytes(segment, remaining);
        if !retained.is_empty() {
            self.chunks.push(retained.to_vec());
            self.bytes += retained.len();
            self.ends_with_newline = retained.ends_with(b"\n");
        }
        self.truncated = segment_truncated || retained.len() < segment.len();
    }

    fn finish(self) -> Value {
        let size = self.chunks.iter().map(Vec::len).sum::<usize>();
        let mut bytes = Vec::with_capacity(size);
        for chunk in self.chunks {
            bytes.extend_from_slice(&chunk);
        }
        json!({
            "patch": String::from_utf8_lossy(&bytes),
            "truncated": self.truncated,
        })
    }
}

fn is_windows_absolute_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    value.starts_with("\\\\")
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'/' || bytes[2] == 92))
}

pub(super) fn workspace_relative_path_safe(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && !trimmed.starts_with('/')
        && !is_windows_absolute_path(trimmed)
        && trimmed
            .split(|ch| ch == '/' || ch as u32 == 92)
            .all(|segment| segment != "." && segment != "..")
}

fn list_untracked_patch_files(cwd: &str, file_path: Option<&str>) -> Result<Vec<String>, WsErr> {
    let mut args = vec![
        "ls-files".to_string(),
        "--others".to_string(),
        "--exclude-standard".to_string(),
        "-z".to_string(),
    ];
    if let Some(file_path) = file_path {
        args.push("--".to_string());
        args.push(format!(":(literal){file_path}"));
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = run(cwd, &refs)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(err(format!(
            "git ls-files failed: {}",
            stderr.trim().lines().next().unwrap_or("git failed")
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|entry| !entry.is_empty() && !entry.ends_with('/'))
        .map(str::to_string)
        .collect())
}

fn append_untracked_patches(
    cwd: &str,
    accumulator: &mut PatchAccumulator,
    files: Option<Vec<String>>,
    max_output_bytes: usize,
) -> Result<(), WsErr> {
    if accumulator.truncated {
        return Ok(());
    }
    let mut files = match files {
        Some(files) => files,
        None => list_untracked_patch_files(cwd, None)?,
    };
    files.sort();
    for file_path in files {
        if accumulator.truncated {
            break;
        }
        let separator_bytes = usize::from(accumulator.bytes > 0 && !accumulator.ends_with_newline);
        if max_output_bytes <= accumulator.bytes + separator_bytes {
            accumulator.truncated = true;
            break;
        }
        let remaining_bytes = max_output_bytes - accumulator.bytes - separator_bytes;
        let args = vec![
            "diff".to_string(),
            "--no-index".to_string(),
            "--patch".to_string(),
            "--no-color".to_string(),
            "--no-ext-diff".to_string(),
            "--no-textconv".to_string(),
            "--src-prefix=a/".to_string(),
            "--dst-prefix=b/".to_string(),
            "--".to_string(),
            "/dev/null".to_string(),
            file_path.clone(),
        ];
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = run(cwd, &refs)?;
        let code = output.status.code().unwrap_or(-1);
        let successful = code == 0 || (code == 1 && !output.stdout.is_empty());
        if !successful {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(err(if stderr.is_empty() {
                format!("git diff --no-index failed: code={code}")
            } else {
                stderr
            }));
        }
        let truncated = output.stdout.len() > remaining_bytes;
        accumulator.append(&output.stdout, truncated, max_output_bytes);
    }
    Ok(())
}

fn tracked_patch_output(cwd: &str, args: &[String], max_output_bytes: usize) -> Result<(Vec<u8>, bool), WsErr> {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = run(cwd, &refs)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(err(format!(
            "git diff failed: {}",
            stderr.trim().lines().next().unwrap_or("git failed")
        )));
    }
    let truncated = output.stdout.len() > max_output_bytes;
    Ok((output.stdout, truncated))
}

fn working_tree_rename_source(cwd: &str, file_path: &str) -> Option<String> {
    let output = run(
        cwd,
        &[
            "diff",
            "--name-status",
            "-z",
            "--diff-filter=R",
            "--no-ext-diff",
            "HEAD",
        ],
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let fields: Vec<&[u8]> = output.stdout.split(|byte| *byte == 0).collect();
    let mut index = 0usize;
    while index + 2 < fields.len() {
        let source = String::from_utf8_lossy(fields[index + 1]).to_string();
        let destination = String::from_utf8_lossy(fields[index + 2]).to_string();
        if destination == file_path {
            return Some(source);
        }
        index += 3;
    }
    None
}

fn run_with_env(
    cwd: &str,
    args: &[&str],
    env: &[(&str, &str)],
) -> Result<std::process::Output, WsErr> {
    let _admission = crate::git_command_admission::acquire("git", cwd, args, false)?;
    let mut command = Command::new("git");
    command.arg("-C").arg(cwd).args(args);
    for (key, value) in env {
        command.env(key, value);
    }
    command
        .output()
        .map_err(|e| err(format!("failed to spawn git: {e}")))
}

fn resolve_commit_object_id(cwd: &str, rev: &str) -> Result<String, WsErr> {
    if rev.starts_with('-') {
        return Err(err(format!("\"{rev}\" is not a valid revision.")));
    }
    let object = format!("{rev}^{{commit}}");
    let output = run(
        cwd,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &object,
        ],
    )?;
    let object_id = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || object_id.is_empty() {
        return Err(err(format!(
            "Cannot resolve \"{rev}\" to a commit in this repository."
        )));
    }
    Ok(object_id)
}

fn parse_gitlink_additions(raw: &[u8]) -> Vec<(String, String)> {
    let fields: Vec<&[u8]> = raw.split(|byte| *byte == 0).collect();
    let mut additions = Vec::new();
    let mut index = 0usize;
    while index + 1 < fields.len() {
        let entry = String::from_utf8_lossy(fields[index]).to_string();
        let parts: Vec<&str> = entry.split_whitespace().collect();
        let file_path = String::from_utf8_lossy(fields[index + 1]).to_string();
        if parts.get(1) == Some(&"160000") && parts.get(3).is_some() && !file_path.is_empty() {
            additions.push((parts[3].to_string(), file_path));
        }
        index += 2;
    }
    additions
}

fn list_untracked_patch_files_with_env(
    cwd: &str,
    file_path: Option<&str>,
    env: &[(&str, &str)],
) -> Result<Vec<String>, WsErr> {
    let mut args = vec![
        "ls-files".to_string(),
        "--others".to_string(),
        "--exclude-standard".to_string(),
        "-z".to_string(),
    ];
    if let Some(file_path) = file_path {
        args.push("--".to_string());
        args.push(format!(":(literal){file_path}"));
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = run_with_env(cwd, &refs, env)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(err(format!(
            "git ls-files failed: {}",
            stderr.trim().lines().next().unwrap_or("git failed")
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|entry| !entry.is_empty() && !entry.ends_with('/'))
        .map(str::to_string)
        .collect())
}

struct RefIndexGuard {
    temp_index_dir: std::path::PathBuf,
    index_value: String,
    seeded_gitlinks: std::collections::HashSet<String>,
}

impl Drop for RefIndexGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.temp_index_dir);
    }
}

impl RefIndexGuard {
    fn env(&self) -> [(&str, &str); 1] {
        [("GIT_INDEX_FILE", self.index_value.as_str())]
    }
}

fn prepare_ref_index(cwd: &str, resolved_ref: &str) -> Result<RefIndexGuard, WsErr> {
    let temp_index_dir = std::env::temp_dir().join(format!(
        "synara-ref-index-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&temp_index_dir)
        .map_err(|error| err(format!("git read-tree failed: {error}")))?;
    let index_value = temp_index_dir.join("index").to_string_lossy().to_string();
    let mut guard = RefIndexGuard {
        temp_index_dir,
        index_value,
        seeded_gitlinks: std::collections::HashSet::new(),
    };
    let index_env = guard.env();
    let read_tree = run_with_env(cwd, &["read-tree", resolved_ref], &index_env)?;
    if !read_tree.status.success() {
        let stderr = String::from_utf8_lossy(&read_tree.stderr).trim().to_string();
        return Err(err(if stderr.is_empty() {
            "git read-tree failed".to_string()
        } else {
            format!("git read-tree failed: {stderr}")
        }));
    }

    let additions_output = run_with_env(
        cwd,
        &[
            "diff",
            "--cached",
            "--raw",
            "--no-abbrev",
            "--no-renames",
            "--diff-filter=AMT",
            "-z",
            resolved_ref,
        ],
        &[("GIT_OPTIONAL_LOCKS", "0")],
    )?;
    if !additions_output.status.success() {
        let stderr = String::from_utf8_lossy(&additions_output.stderr).trim().to_string();
        return Err(err(if stderr.is_empty() {
            "git diff failed".to_string()
        } else {
            stderr
        }));
    }
    let mut seeded_gitlinks = std::collections::HashSet::new();
    for (object_id, file_path) in parse_gitlink_additions(&additions_output.stdout) {
        let cacheinfo = format!("160000,{object_id},{file_path}");
        let seeded = run_with_env(
            cwd,
            &[
                "update-index",
                "--add",
                "--replace",
                "--cacheinfo",
                &cacheinfo,
            ],
            &index_env,
        )?;
        if !seeded.status.success() {
            let stderr = String::from_utf8_lossy(&seeded.stderr).trim().to_string();
            return Err(err(if stderr.is_empty() {
                "git update-index failed".to_string()
            } else {
                stderr
            }));
        }
        seeded_gitlinks.insert(file_path);
    }
    guard.seeded_gitlinks = seeded_gitlinks;
    Ok(guard)
}

fn list_working_tree_additions_against_ref(
    cwd: &str,
    resolved_ref: &str,
    guard: &RefIndexGuard,
) -> Result<Vec<String>, WsErr> {
    let index_env = guard.env();
    let mut addition_set = std::collections::HashSet::new();
    for file in list_untracked_patch_files_with_env(cwd, None, &index_env)? {
        addition_set.insert(file);
    }
    let tracked_additions = run_with_env(
        cwd,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "--diff-filter=A",
            "-z",
            resolved_ref,
        ],
        &[("GIT_OPTIONAL_LOCKS", "0")],
    )?;
    if !tracked_additions.status.success() {
        let stderr = String::from_utf8_lossy(&tracked_additions.stderr).trim().to_string();
        return Err(err(if stderr.is_empty() {
            "git diff failed".to_string()
        } else {
            stderr
        }));
    }
    for file in String::from_utf8_lossy(&tracked_additions.stdout)
        .split('\0')
        .filter(|entry| !entry.is_empty())
    {
        addition_set.insert(file.to_string());
    }
    Ok(addition_set
        .into_iter()
        .filter(|file| {
            let without_slash = file.strip_suffix('/').unwrap_or(file);
            !guard.seeded_gitlinks.contains(without_slash)
        })
        .collect())
}

fn read_ref_patch(cwd: &str, compare_ref: &str) -> Result<Value, WsErr> {
    let resolved_ref = resolve_commit_object_id(cwd, compare_ref)?;
    let guard = prepare_ref_index(cwd, &resolved_ref)?;
    let index_env = guard.env();
    let tracked_args = vec![
        "diff".to_string(),
        "--patch".to_string(),
        "--no-color".to_string(),
        "--no-ext-diff".to_string(),
        "--no-textconv".to_string(),
        "--src-prefix=a/".to_string(),
        "--dst-prefix=b/".to_string(),
        resolved_ref.clone(),
    ];
    let tracked_refs: Vec<&str> = tracked_args.iter().map(String::as_str).collect();
    let tracked = run_with_env(cwd, &tracked_refs, &index_env)?;
    if !tracked.status.success() {
        let stderr = String::from_utf8_lossy(&tracked.stderr);
        return Err(err(format!(
            "git diff failed: {}",
            stderr.trim().lines().next().unwrap_or("git failed")
        )));
    }
    let additions = list_working_tree_additions_against_ref(cwd, &resolved_ref, &guard)?;
    let max_output_bytes = BRANCH_DIFF_MAX_BYTES;
    let mut accumulator = PatchAccumulator::new();
    accumulator.append(
        &tracked.stdout,
        tracked.stdout.len() > max_output_bytes,
        max_output_bytes,
    );
    append_untracked_patches(cwd, &mut accumulator, Some(additions), max_output_bytes)?;
    Ok(accumulator.finish())
}

fn read_working_tree_diff(cwd: &str, payload: &Value) -> Result<Value, WsErr> {
    require_repo(cwd)?;
    let scope = payload
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("workingTree");
    let file_path = payload.get("filePath").and_then(Value::as_str);
    if file_path.is_some() && scope != "workingTree" {
        return Err(err(
            "File-scoped diffs are only supported for the working tree scope.",
        ));
    }
    let compare_ref = payload.get("compareRef").and_then(Value::as_str);
    if scope == "ref" && compare_ref.map(str::trim).unwrap_or("").is_empty() {
        return Err(err(
            "A branch or commit is required to compare the working tree against.",
        ));
    }
    if scope == "ref" {
        return read_ref_patch(cwd, compare_ref.map(str::trim).unwrap_or(""));
    }

    let head_exists = has_head(cwd);
    let mut paths = Vec::new();
    let mut scoped_untracked = None;
    if let Some(file_path) = file_path {
        if !workspace_relative_path_safe(file_path) || file_path.contains('\0') {
            return Err(err("File path must be a workspace-relative file path."));
        }
        let native_path = std::path::Path::new(cwd).join(file_path);
        let is_directory = match std::fs::symlink_metadata(&native_path) {
            Ok(metadata) => metadata.is_dir(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(err(error.to_string())),
        };
        let base_type = if head_exists {
            let object = format!("HEAD:{file_path}");
            run(cwd, &["cat-file", "-t", &object]).ok()
        } else {
            None
        };
        if is_directory
            || base_type
                .as_ref()
                .filter(|output| output.status.success())
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
                .as_deref()
                == Some("tree")
        {
            return Err(err("A file diff cannot target a directory."));
        }
        let untracked = list_untracked_patch_files(cwd, Some(file_path))?;
        if head_exists
            && base_type
                .as_ref()
                .map(|output| !output.status.success())
                .unwrap_or(false)
            && !untracked.iter().any(|entry| entry == file_path)
        {
            if let Some(source) = working_tree_rename_source(cwd, file_path) {
                paths.push(file_path.to_string());
                paths.push(source);
            }
        }
        if paths.is_empty() {
            paths.push(file_path.to_string());
        }
        scoped_untracked = Some(untracked);
    }

    let mut args = vec!["diff".to_string()];
    let (max_output_bytes, include_untracked) = match scope {
        "staged" => {
            args.push("--cached".to_string());
            args.push("--patch".to_string());
            (DIFF_MAX_BYTES, false)
        }
        "branch" => {
            args.push("--patch".to_string());
            args.push("--minimal".to_string());
            (BRANCH_DIFF_MAX_BYTES, true)
        }
        "ref" => {
            args.push("--patch".to_string());
            (BRANCH_DIFF_MAX_BYTES, false)
        }
        "unstaged" => {
            args.push("--patch".to_string());
            (DIFF_MAX_BYTES, true)
        }
        _ => {
            args.push("--patch".to_string());
            (DIFF_MAX_BYTES, true)
        }
    };
    for flag in [
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ] {
        args.push(flag.to_string());
    }
    match scope {
        "unstaged" | "staged" => {}
        "branch" => args.push(resolve_branch_merge_base(cwd)?),
        "ref" => args.push(compare_ref.unwrap_or("HEAD").to_string()),
        _ => args.push(if head_exists {
            "HEAD".to_string()
        } else {
            EMPTY_TREE.to_string()
        }),
    }
    if file_path.is_some() {
        args.push("--".to_string());
        for path in &paths {
            args.push(format!(":(literal){path}"));
        }
    }
    let (tracked, tracked_truncated) = tracked_patch_output(cwd, &args, max_output_bytes)?;
    let mut accumulator = PatchAccumulator::new();
    accumulator.append(&tracked, tracked_truncated, max_output_bytes);
    if include_untracked {
        append_untracked_patches(cwd, &mut accumulator, scoped_untracked, max_output_bytes)?;
    }
    Ok(accumulator.finish())
}

fn parse_numstat_entries_z(raw: &[u8]) -> Vec<(String, u64, u64)> {
    let records: Vec<&[u8]> = raw.split(|byte| *byte == 0).collect();
    let mut entries = Vec::new();
    let mut index = 0usize;
    while index < records.len() {
        let record = String::from_utf8_lossy(records[index]).to_string();
        index += 1;
        if record.is_empty() {
            continue;
        }
        let Some(first_tab) = record.find('\t') else {
            continue;
        };
        let Some(second_tab_offset) = record[first_tab + 1..].find('\t') else {
            continue;
        };
        let second_tab = first_tab + 1 + second_tab_offset;
        let added_raw = &record[..first_tab];
        let deleted_raw = &record[first_tab + 1..second_tab];
        let mut file_path = record[second_tab + 1..].to_string();
        if file_path.is_empty() {
            index += 1;
            file_path = records
                .get(index)
                .map(|value| String::from_utf8_lossy(value).to_string())
                .unwrap_or_default();
        }
        if file_path.is_empty() {
            continue;
        }
        entries.push((
            file_path,
            added_raw.parse::<u64>().unwrap_or(0),
            deleted_raw.parse::<u64>().unwrap_or(0),
        ));
    }
    entries
}

fn summarize_numstat_outputs_z(outputs: &[Vec<u8>]) -> (u64, u64, usize) {
    let mut by_path: std::collections::HashMap<String, (u64, u64)> = std::collections::HashMap::new();
    for output in outputs {
        for (path, insertions, deletions) in parse_numstat_entries_z(output) {
            let entry = by_path.entry(path).or_insert((0, 0));
            entry.0 += insertions;
            entry.1 += deletions;
        }
    }
    let additions = by_path.values().map(|(insertions, _)| *insertions).sum();
    let deletions = by_path.values().map(|(_, deletions)| *deletions).sum();
    (additions, deletions, by_path.len())
}

fn successful_no_index_diff(output: &std::process::Output) -> bool {
    output.status.success() || (output.status.code() == Some(1) && !output.stdout.is_empty())
}

fn read_untracked_numstats(
    cwd: &str,
    files: Option<Vec<String>>,
) -> Result<Vec<Vec<u8>>, WsErr> {
    let mut files = match files {
        Some(files) => files,
        None => list_untracked_patch_files(cwd, None)?,
    };
    files.sort();
    let mut outputs = Vec::new();
    for file in files {
        let output = run(
            cwd,
            &[
                "diff",
                "--no-index",
                "--numstat",
                "-z",
                "--",
                "/dev/null",
                &file,
            ],
        )?;
        if successful_no_index_diff(&output) {
            outputs.push(output.stdout);
            continue;
        }
        if output.status.code() == Some(1)
            && output.stdout.is_empty()
            && std::fs::symlink_metadata(std::path::Path::new(cwd).join(&file))
                .map(|_| false)
                .unwrap_or_else(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            continue;
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(err(if stderr.is_empty() {
            format!(
                "git diff --no-index --numstat -z -- /dev/null {file} failed: code={}",
                output.status.code().map(|code| code.to_string()).unwrap_or_else(|| "null".to_string())
            )
        } else {
            stderr
        }));
    }
    Ok(outputs)
}

fn tracked_numstat(
    cwd: &str,
    args: &[&str],
    env: &[(&str, &str)],
) -> Result<Vec<u8>, WsErr> {
    let output = if env.is_empty() {
        run(cwd, args)?
    } else {
        run_with_env(cwd, args, env)?
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(err(format!(
            "git diff failed: {}",
            stderr.trim().lines().next().unwrap_or("git failed")
        )));
    }
    Ok(output.stdout)
}

fn resolve_branch_merge_base(cwd: &str) -> Result<String, WsErr> {
    let base_branch = upstream_branch(cwd).or_else(|| {
        current_branch(cwd)
            .and_then(|branch| crate::git_pr::resolve_base_branch_for_no_upstream(cwd, &branch))
    });
    let Some(base_branch) = base_branch else {
        return Err(err("Cannot resolve a base branch for the current branch diff."));
    };
    let output = run(cwd, &["merge-base", &base_branch, "HEAD"])?;
    let merge_base = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || merge_base.is_empty() {
        return Err(err("Cannot resolve the merge base for the current branch diff."));
    }
    Ok(merge_base)
}

fn diff_stats_totals(cwd: &str, scope: &str, compare_ref: Option<&str>) -> Result<Value, WsErr> {
    let mut outputs = Vec::new();
    match scope {
        "staged" => {
            outputs.push(tracked_numstat(
                cwd,
                &["diff", "--cached", "--numstat", "-z", "--no-ext-diff"],
                &[],
            )?);
        }
        "unstaged" => {
            outputs.push(tracked_numstat(
                cwd,
                &["diff", "--numstat", "-z", "--no-ext-diff"],
                &[],
            )?);
            outputs.extend(read_untracked_numstats(cwd, None)?);
        }
        "branch" => {
            let merge_base = resolve_branch_merge_base(cwd)?;
            outputs.push(tracked_numstat(
                cwd,
                &[
                    "diff",
                    "--numstat",
                    "-z",
                    "--minimal",
                    "--no-ext-diff",
                    &merge_base,
                ],
                &[],
            )?);
            outputs.extend(read_untracked_numstats(cwd, None)?);
        }
        "ref" => {
            let resolved_ref = resolve_commit_object_id(cwd, compare_ref.unwrap_or(""))?;
            let guard = prepare_ref_index(cwd, &resolved_ref)?;
            let index_env = guard.env();
            outputs.push(tracked_numstat(
                cwd,
                &["diff", "--numstat", "-z", "--no-ext-diff", &resolved_ref],
                &index_env,
            )?);
            let additions = list_working_tree_additions_against_ref(cwd, &resolved_ref, &guard)?;
            outputs.extend(read_untracked_numstats(cwd, Some(additions))?);
        }
        _ => {
            let base = if has_head(cwd) { "HEAD" } else { EMPTY_TREE };
            outputs.push(tracked_numstat(
                cwd,
                &["diff", "--numstat", "-z", "--no-ext-diff", base],
                &[],
            )?);
            outputs.extend(read_untracked_numstats(cwd, None)?);
        }
    }
    let (additions, deletions, file_count) = summarize_numstat_outputs_z(&outputs);
    Ok(json!({
        "additions": additions,
        "deletions": deletions,
        "fileCount": file_count,
    }))
}

fn working_tree_diff_stats(cwd: &str, payload: &Value) -> Result<Value, WsErr> {
    require_repo(cwd)?;
    if payload.get("filePath").is_some() {
        return Err(err("File-scoped diff statistics are not supported."));
    }
    let scope = payload
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("workingTree");
    let compare_ref = payload.get("compareRef").and_then(Value::as_str);
    if scope == "ref" && compare_ref.map(str::trim).unwrap_or("").is_empty() {
        return Err(err(
            "A branch or commit is required to compare the working tree against.",
        ));
    }
    diff_stats_totals(cwd, scope, compare_ref.map(str::trim))
}

/// Seconds since epoch → `YYYY-MM-DDTHH:MM:SSZ` (UTC).
fn unix_to_iso(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, m, s) = (rem / 3600, rem % 3600 / 60, rem % 60);
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.000Z")
}

fn parse_git_blame_porcelain(output: &str) -> Option<Value> {
    let parse_header = |line: &str| -> Option<String> {
        static BLAME_HEADER_PATTERN: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| {
                regex::Regex::new(r"^([0-9a-f]{40,64}) \d+ \d+(?: \d+)?$").unwrap()
            });
        BLAME_HEADER_PATTERN
            .captures(line)
            .and_then(|captures| captures.get(1))
            .map(|capture| capture.as_str().to_string())
    };
    let strip_angle_brackets = |value: &str| -> String {
        let trimmed = value.trim();
        if trimmed.starts_with('<') && trimmed.ends_with('>') {
            trimmed[1..trimmed.len().saturating_sub(1)].trim().to_string()
        } else {
            trimmed.to_string()
        }
    };
    let format_time = |value: &str| -> String {
        let Ok(seconds) = value.trim().parse::<i64>() else {
            return String::new();
        };
        if seconds.saturating_abs() > 8_640_000_000_000 {
            return String::new();
        }
        unix_to_iso(seconds)
    };

    let mut sha: Option<String> = None;
    let mut author = String::new();
    let mut author_email = String::new();
    let mut author_time = String::new();
    let mut summary = String::new();
    for line in output.split('\n') {
        if line.starts_with('\t') {
            break;
        }
        if sha.is_none() {
            sha = parse_header(line);
            continue;
        }
        if let Some(value) = line.strip_prefix("author-mail ") {
            author_email = strip_angle_brackets(value);
        } else if let Some(value) = line.strip_prefix("author-time ") {
            author_time = format_time(value);
        } else if let Some(value) = line.strip_prefix("author ") {
            author = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("summary ") {
            summary = value.trim().to_string();
        }
    }
    let sha = sha?;
    let uncommitted = sha.bytes().all(|byte| byte == b'0');
    Some(json!({
        "sha": sha,
        "shortSha": if uncommitted { String::new() } else { sha.chars().take(7).collect() },
        "author": author,
        "authorEmail": author_email,
        "authorTime": author_time,
        "summary": if uncommitted { String::new() } else { summary },
        "uncommitted": uncommitted,
    }))
}

fn uncommitted_blame_result() -> Value {
    json!({
        "sha": "0".repeat(40),
        "shortSha": "",
        "author": "",
        "authorEmail": "",
        "authorTime": "",
        "summary": "",
        "uncommitted": true,
    })
}

fn blame_line(cwd: &str, payload: &Value) -> Result<Value, WsErr> {
    require_repo(cwd)?;
    let file = str_arg(payload, "filePath")?.to_string();
    let line = payload
        .get("line")
        .and_then(Value::as_u64)
        .filter(|l| *l >= 1)
        .ok_or_else(|| err("`line` must be a positive integer"))?;
    let requested_rev = payload
        .get("rev")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let resolved_rev = if payload.get("base").and_then(Value::as_str) == Some("branch") {
        Some(resolve_branch_merge_base(cwd)?)
    } else if requested_rev.is_empty() {
        None
    } else {
        Some(resolve_commit_object_id(cwd, requested_rev)?)
    };
    let range = format!("{line},{line}");
    let mut args: Vec<&str> = vec!["blame", "--porcelain", "-L", &range];
    if let Some(rev) = &resolved_rev {
        args.push(rev);
    }
    args.push("--");
    args.push(&file);
    let output = run(cwd, &args)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let lower = stderr.to_lowercase();
        if resolved_rev.is_none() && (lower.contains("no such path") || lower.contains("no such ref")) {
            return Ok(uncommitted_blame_result());
        }
        return Err(err(if stderr.is_empty() {
            "git blame failed".to_string()
        } else {
            stderr
        }));
    }
    parse_git_blame_porcelain(&String::from_utf8_lossy(&output.stdout))
        .ok_or_else(|| err("git blame returned no attribution for this line."))
}

fn read_file_at_rev(cwd: &str, payload: &Value) -> Result<Value, WsErr> {
    require_repo(cwd)?;
    let file = str_arg(payload, "filePath")?.trim().to_string();
    if file.len() > 2048 {
        return Err(err("`filePath` is too long"));
    }
    if !workspace_relative_path_safe(&file) {
        return Err(err("File path must be a workspace-relative path."));
    }
    let max_bytes = payload
        .get("maxBytes")
        .and_then(Value::as_u64)
        .map(|n| n.min(READ_FILE_MAX_BYTES as u64) as usize)
        .unwrap_or(READ_FILE_MAX_BYTES);
    let base = payload.get("base").and_then(Value::as_str);
    let (resolved_rev, blob_ref) = match base {
        Some("index") => ("index".to_string(), format!(":0:{file}")),
        Some("branch") => {
            let merge_base = resolve_branch_merge_base(cwd)?;
            (merge_base.clone(), format!("{merge_base}:{file}"))
        }
        _ => {
            let requested = payload
                .get("rev")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|rev| !rev.is_empty())
                .unwrap_or("HEAD");
            let resolved = resolve_commit_object_id(cwd, requested)?;
            (resolved.clone(), format!("{resolved}:{file}"))
        }
    };

    let size = run(cwd, &["cat-file", "-s", &blob_ref])?;
    if !size.status.success() {
        return Ok(json!({
            "contents": "",
            "resolvedRev": resolved_rev,
            "missing": true,
            "truncated": false,
        }));
    }
    let blob_size = String::from_utf8_lossy(&size.stdout)
        .trim()
        .parse::<usize>()
        .unwrap_or(0);
    let truncated = blob_size > max_bytes;
    let output = run(cwd, &["cat-file", "blob", &blob_ref])?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(err(format!(
            "git cat-file failed: {}",
            stderr.trim().lines().next().unwrap_or("git failed")
        )));
    }
    let bytes = &output.stdout[..output.stdout.len().min(max_bytes)];
    if bytes.contains(&0) {
        return Err(err("File at this revision appears to be binary."));
    }
    Ok(json!({
        "contents": String::from_utf8_lossy(bytes),
        "resolvedRev": resolved_rev,
        "missing": false,
        "truncated": truncated,
    }))
}

pub(crate) fn list_branches(cwd: &str) -> Result<Value, WsErr> {
    let is_repo = ok(cwd, &["rev-parse", "--is-inside-work-tree"]);
    if !is_repo {
        return Ok(json!({"branches": [], "isRepo": false, "hasOriginRemote": false}));
    }
    let current = current_branch(cwd).unwrap_or_default();
    // Branch name -> worktree path for linked checkouts.
    let wt_out = stdout(cwd, &["worktree", "list", "--porcelain"], "git").unwrap_or_default();
    let mut worktrees: Vec<(String, String)> = Vec::new(); // (branch, path)
    let mut wt_path = String::new();
    for line in wt_out.lines().chain(std::iter::once("")) {
        if let Some(p) = line.strip_prefix("worktree ") {
            wt_path = p.to_string();
        } else if let Some(b) = line.strip_prefix("branch refs/heads/") {
            worktrees.push((b.to_string(), wt_path.clone()));
        } else if line.is_empty() {
            wt_path.clear();
        }
    }
    let default_remote = stdout(
        cwd,
        &["symbolic-ref", "-q", "--short", "refs/remotes/origin/HEAD"],
        "git",
    )
    .map(|s| s.trim().to_string())
    .ok()
    .filter(|s| !s.is_empty());
    let default_local = default_remote
        .as_deref()
        .and_then(|d| d.split_once('/').map(|(_, b)| b.to_string()))
        .or_else(|| {
            ["main", "master"]
                .iter()
                .find(|n| {
                    ok(
                        cwd,
                        &["show-ref", "--verify", "-q", &format!("refs/heads/{n}")],
                    )
                })
                .map(|s| s.to_string())
        });
    let out = stdout(
        cwd,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(refname:short)",
            "refs/heads",
            "refs/remotes",
        ],
        "git for-each-ref failed",
    )?;
    let has_origin = ok(cwd, &["remote", "get-url", "origin"]);
    let mut branches = Vec::new();
    for line in out.lines() {
        let (full, short) = line.split_once('\0').unwrap_or((line, ""));
        if short.is_empty() || short.ends_with("/HEAD") {
            continue;
        }
        if let Some(local) = full.strip_prefix("refs/heads/") {
            let wt = worktrees
                .iter()
                .find(|(b, _)| b == local)
                .map(|(_, p)| Value::String(p.clone()))
                .unwrap_or(Value::Null);
            branches.push(json!({
                "name": local,
                "current": local == current,
                "isDefault": default_local.as_deref() == Some(local),
                "worktreePath": wt,
            }));
        } else if let Some(rest) = full.strip_prefix("refs/remotes/") {
            let remote = rest.split('/').next().unwrap_or("");
            branches.push(json!({
                "name": rest,
                "isRemote": true,
                "remoteName": remote,
                "current": false,
                "isDefault": default_remote.as_deref() == Some(rest),
                "worktreePath": Value::Null,
            }));
        }
    }
    Ok(json!({
        "branches": branches,
        "isRepo": true,
        "hasOriginRemote": has_origin,
    }))
}

const COMMIT_HISTORY_FIELD_SEPARATOR: char = '\u{1f}';
const COMMIT_HISTORY_RECORD_SEPARATOR: char = '\u{1e}';
const COMMIT_HISTORY_LIST_FORMAT: &str = "%H%x1f%h%x1f%P%x1f%an%x1f%ae%x1f%cI%x1f%D%x1f%s%x1e";
const COMMIT_HISTORY_DETAIL_FORMAT: &str =
    "%H%x1f%h%x1f%P%x1f%an%x1f%ae%x1f%cI%x1f%D%x1f%s%x1f%B%x1e";

fn strip_ref_prefix<'a>(ref_name: &'a str, prefix: &str) -> &'a str {
    ref_name.strip_prefix(prefix).map(str::trim).unwrap_or("")
}

fn push_commit_ref(refs: &mut Vec<Value>, name: &str, kind: &str, checked_out: bool) {
    if name.is_empty()
        || refs.iter().any(|r| {
            r.get("name").and_then(Value::as_str) == Some(name)
                && r.get("kind").and_then(Value::as_str) == Some(kind)
        })
    {
        return;
    }
    refs.push(json!({"name": name, "kind": kind, "checkedOut": checked_out}));
}

fn parse_commit_ref_decorations(decoration: &str) -> Vec<Value> {
    let mut refs = Vec::new();
    for raw in decoration.split(", ") {
        let entry = raw.trim();
        if entry.is_empty() {
            continue;
        }
        if let Some(tag_ref) = entry.strip_prefix("tag: ") {
            let name = strip_ref_prefix(tag_ref, "refs/tags/");
            push_commit_ref(&mut refs, name, "tag", false);
            continue;
        }
        if let Some((source, target)) = entry.split_once(" -> ") {
            if source.trim() == "HEAD" {
                push_commit_ref(&mut refs, "HEAD", "head", false);
                let local = strip_ref_prefix(target.trim(), "refs/heads/");
                if !local.is_empty() {
                    push_commit_ref(&mut refs, local, "branch", true);
                } else {
                    let remote = strip_ref_prefix(target.trim(), "refs/remotes/");
                    push_commit_ref(&mut refs, remote, "remote", false);
                }
            }
            continue;
        }
        if entry == "HEAD" {
            push_commit_ref(&mut refs, "HEAD", "head", false);
            continue;
        }
        let local = strip_ref_prefix(entry, "refs/heads/");
        if !local.is_empty() {
            push_commit_ref(&mut refs, local, "branch", false);
            continue;
        }
        let remote = strip_ref_prefix(entry, "refs/remotes/");
        if !remote.is_empty() {
            push_commit_ref(&mut refs, remote, "remote", false);
            continue;
        }
        let tag = strip_ref_prefix(entry, "refs/tags/");
        push_commit_ref(&mut refs, tag, "tag", false);
    }
    refs
}

fn starts_with_commit_id(record: &str) -> bool {
    let fields: Vec<&str> = record.split(COMMIT_HISTORY_FIELD_SEPARATOR).collect();
    fields.len() > 2
        && fields[0].len() == 40
        && fields[0].chars().all(|c| c.is_ascii_hexdigit())
        && fields[1].len() >= 4
        && fields[1].chars().all(|c| c.is_ascii_hexdigit())
}

fn split_commit_records(output: &str) -> Vec<String> {
    let mut records: Vec<String> = Vec::new();
    for part in output.split(COMMIT_HISTORY_RECORD_SEPARATOR) {
        let record = part.trim_start_matches(['\r', '\n']);
        if record.trim().is_empty() {
            continue;
        }
        if !records.is_empty() && !starts_with_commit_id(record) {
            if let Some(previous) = records.last_mut() {
                previous.push(COMMIT_HISTORY_RECORD_SEPARATOR);
                previous.push_str(record);
            }
            continue;
        }
        records.push(record.to_string());
    }
    records
}

fn parse_parents(value: &str) -> Vec<Value> {
    value
        .split(' ')
        .map(str::trim)
        .filter(|sha| !sha.is_empty())
        .map(|sha| json!(sha))
        .collect()
}

fn parse_commit_history_log(output: &str) -> Vec<Value> {
    let mut commits = Vec::new();
    for record in split_commit_records(output) {
        let fields: Vec<&str> = record.split(COMMIT_HISTORY_FIELD_SEPARATOR).collect();
        if fields.len() < 8 || fields[0].is_empty() || fields[1].is_empty() {
            continue;
        }
        commits.push(json!({
            "sha": fields[0],
            "shortSha": fields[1],
            "parents": parse_parents(fields[2]),
            "authorName": fields[3],
            "authorEmail": fields[4],
            "committedAt": fields[5],
            "refs": parse_commit_ref_decorations(fields[6]),
            "subject": fields[7..].join(&COMMIT_HISTORY_FIELD_SEPARATOR.to_string()),
        }));
    }
    commits
}

fn parse_commit_detail_log(output: &str) -> Option<(Value, String)> {
    let record = split_commit_records(output).into_iter().next()?;
    let fields: Vec<&str> = record.split(COMMIT_HISTORY_FIELD_SEPARATOR).collect();
    if fields.len() < 9 || fields[0].is_empty() || fields[1].is_empty() {
        return None;
    }
    let body = fields[8..].join(&COMMIT_HISTORY_FIELD_SEPARATOR.to_string());
    let message = if body.trim().is_empty() {
        fields[7].to_string()
    } else {
        body.trim_end().to_string()
    };
    Some((
        json!({
            "sha": fields[0],
            "shortSha": fields[1],
            "parents": parse_parents(fields[2]),
            "authorName": fields[3],
            "authorEmail": fields[4],
            "committedAt": fields[5],
            "refs": parse_commit_ref_decorations(fields[6]),
            "subject": fields[7],
        }),
        message,
    ))
}

fn empty_commit_history(stderr: &str) -> bool {
    let normalized = stderr.to_lowercase();
    normalized.contains("does not have any commits yet")
        || normalized.contains("not a git repository")
}

fn list_commit_history(cwd: &str, payload: &Value) -> Result<Value, WsErr> {
    require_repo(cwd)?;
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(100)
        .clamp(1, 200);
    let skip = payload.get("skip").and_then(Value::as_u64).unwrap_or(0);
    let include_remote = payload
        .get("includeRemoteBranches")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let refs: Vec<String> = payload
        .get("refs")
        .and_then(Value::as_array)
        .map(|refs| {
            refs.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|r| rev_ok(r))
                .take(32)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let single_ref = payload
        .get("ref")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|r| rev_ok(r))
        .map(str::to_string);

    let mut args: Vec<String> = vec![
        "log".into(),
        "--date-order".into(),
        "--decorate=full".into(),
        "--no-color".into(),
        "--no-show-signature".into(),
        format!("--format={COMMIT_HISTORY_LIST_FORMAT}"),
        "-n".into(),
        (limit + 1).to_string(),
        "--skip".into(),
        skip.to_string(),
    ];
    if !refs.is_empty() {
        args.extend(refs);
    } else if let Some(reference) = single_ref {
        args.push(reference);
    } else {
        args.extend([
            "--exclude=refs/stash".into(),
            "--exclude=refs/synara/checkpoints/*".into(),
            "--exclude=refs/notes/*".into(),
            "--exclude=refs/replace/*".into(),
            "--exclude=refs/bisect/*".into(),
        ]);
        if !include_remote {
            args.push("--exclude=refs/remotes/*".into());
        }
        args.push("--all".into());
    }
    args.push("--".into());
    let refs_args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run(cwd, &refs_args)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if empty_commit_history(&stderr) {
            return Ok(json!({"commits": [], "hasMore": false}));
        }
        return Err(err(format!(
            "git log failed: {}",
            stderr.trim().lines().next().unwrap_or("git failed")
        )));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let parsed = parse_commit_history_log(&text);
    let has_more = parsed.len() as u64 > limit;
    Ok(json!({
        "commits": parsed.into_iter().take(limit as usize).collect::<Vec<_>>(),
        "hasMore": has_more,
    }))
}

fn read_commit_diff(cwd: &str, payload: &Value) -> Result<Value, WsErr> {
    require_repo(cwd)?;
    let sha = str_arg(payload, "sha")?;
    if !rev_ok(sha) {
        return Err(err("invalid commit revision"));
    }
    let detail_format = format!("--format={COMMIT_HISTORY_DETAIL_FORMAT}");
    let detail_out = stdout(
        cwd,
        &[
            "log",
            "-1",
            "--decorate=full",
            "--no-color",
            "--no-show-signature",
            &detail_format,
            sha,
            "--",
        ],
        "git commit metadata failed",
    )?;
    let (commit, message) = parse_commit_detail_log(&detail_out)
        .ok_or_else(|| err(format!("commit {sha} could not be read")))?;
    let merge = commit
        .get("parents")
        .and_then(Value::as_array)
        .map(|parents| parents.len() > 1)
        .unwrap_or(false);
    let first_parent_range = format!("{sha}^1");
    let patch_args: Vec<&str> = if merge {
        vec![
            "diff",
            "--patch",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &first_parent_range,
            sha,
            "--",
        ]
    } else {
        vec![
            "show",
            "--format=",
            "--patch",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-show-signature",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            sha,
            "--",
        ]
    };
    let patch = stdout(cwd, &patch_args, "git commit diff failed")?;
    let truncated = patch.len() > DIFF_MAX_BYTES;
    let patch = if truncated {
        patch.chars().take(DIFF_MAX_BYTES).collect::<String>()
    } else {
        patch
    };
    Ok(json!({"commit": commit, "message": message, "patch": patch, "truncated": truncated}))
}

fn list_recent_commits(cwd: &str, payload: &Value) -> Result<Value, WsErr> {
    require_repo(cwd)?;
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(20)
        .clamp(1, 50);
    let n = limit.to_string();
    let out = stdout(
        cwd,
        &["log", "-n", &n, "--format=%H%x00%h%x00%s%x00%cI"],
        "git log failed",
    )?;
    let commits: Vec<Value> = out
        .lines()
        .filter_map(|l| {
            let mut p = l.splitn(4, '\0');
            Some(json!({
                "sha": p.next()?,
                "shortSha": p.next()?,
                "subject": p.next()?,
                "committedAt": p.next()?,
            }))
        })
        .collect();
    Ok(json!({"commits": commits}))
}

fn stash_info(cwd: &str) -> Result<Value, WsErr> {
    let list_args = ["stash", "list", "-n", "1", "--format=%gd%x09%gs"];
    let list = crate::git_pr::git_timed_output_required(
        "GitCore.stashInfo.list",
        cwd,
        &list_args,
        STASH_INFO_TIMEOUT,
        None,
    )?;
    let stash_line = list.stdout.trim();
    let (stash_ref, message) = match stash_line.find('\t') {
        Some(index) => (
            stash_line[..index].trim().to_string(),
            stash_line[index + 1..].trim().to_string(),
        ),
        None => (
            stash_line.trim().to_string(),
            stash_line.trim().to_string(),
        ),
    };
    if stash_ref.is_empty() || message.is_empty() {
        return Err(crate::git_pr::git_command_error(
            "GitCore.stashInfo",
            cwd,
            &list_args,
            "No stash entry is available.",
        ));
    }

    let branch = crate::git_pr::git_timed_output_required(
        "GitCore.stashInfo.branch",
        cwd,
        &["branch", "--show-current"],
        STASH_INFO_TIMEOUT,
        None,
    )
    .ok()
    .map(|output| output.stdout.trim().to_string())
    .filter(|branch| !branch.is_empty());
    let files_output = crate::git_pr::git_timed_output_required(
        "GitCore.stashInfo.files",
        cwd,
        &[
            "stash",
            "show",
            "--include-untracked",
            "--name-only",
            stash_ref.as_str(),
        ],
        STASH_INFO_TIMEOUT,
        None,
    )
    .map(|output| output.stdout)
    .unwrap_or_default();
    Ok(json!({
        "cwd": cwd,
        "branch": branch,
        "stashRef": stash_ref,
        "message": message,
        "files": parse_non_empty_line_list(&files_output),
    }))
}

fn pull(cwd: &str) -> Result<Value, WsErr> {
    require_repo(cwd)?;
    let branch = current_branch(cwd).ok_or_else(|| err("not on a branch"))?;
    let upstream = upstream_branch(cwd);
    if upstream.is_none() {
        return Err(err(format!("branch `{branch}` has no upstream")));
    }
    let behind = stdout(
        cwd,
        &["rev-list", "--count", "HEAD..@{upstream}"],
        "git rev-list failed",
    )
    .ok()
    .and_then(|s| s.trim().parse::<u64>().ok())
    .unwrap_or(0);
    if behind == 0 {
        return Ok(json!({
            "status": "skipped_up_to_date",
            "branch": branch,
            "upstreamBranch": upstream,
        }));
    }
    stdout(cwd, &["pull", "--ff-only"], "git pull failed")?;
    Ok(json!({
        "status": "pulled",
        "branch": branch,
        "upstreamBranch": upstream,
    }))
}

fn stage_files(cwd: &str, payload: &Value, unstage: bool) -> Result<Value, WsErr> {
    require_repo(cwd)?;
    let paths: Vec<String> = payload
        .get("paths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    if paths.is_empty() {
        return Err(err("`paths` must be a non-empty array"));
    }
    let mut args: Vec<&str> = if unstage {
        vec!["restore", "--staged", "--"]
    } else {
        vec!["add", "--"]
    };
    args.extend(paths.iter().map(String::as_str));
    let out = run(cwd, &args)?;
    if !out.status.success() && unstage {
        // `restore --staged` cannot handle every index shape (unborn HEAD);
        // `reset --` covers them.
        let mut args: Vec<&str> = vec!["reset", "-q", "--"];
        args.extend(paths.iter().map(String::as_str));
        run(cwd, &args)?;
    }
    Ok(json!({"ok": true}))
}

const STASH_LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const STASH_MUTATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const STASH_INFO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const STASH_DROP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

fn parse_non_empty_line_list(input: &str) -> Vec<String> {
    input
        .trim()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_stash_entries(input: &str) -> Vec<(String, String)> {
    parse_non_empty_line_list(input)
        .into_iter()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let stash_ref = parts.next()?;
            let hash = parts.next()?;
            Some((stash_ref.to_string(), hash.to_string()))
        })
        .collect()
}

fn list_stash_entries(cwd: &str, operation: &str) -> Result<Vec<(String, String)>, WsErr> {
    let args = ["stash", "list", "--format=%gd %H"];
    let output = crate::git_pr::git_timed_output_required(
        operation,
        cwd,
        &args,
        STASH_LIST_TIMEOUT,
        None,
    )?;
    Ok(parse_stash_entries(&output.stdout))
}

fn drop_stash_by_hash(cwd: &str, hash: &str) -> Result<(), WsErr> {
    let entries = list_stash_entries(cwd, "GitCore.dropStashByHash.list")?;
    let Some((stash_ref, _)) = entries.into_iter().find(|(_, entry_hash)| entry_hash == hash) else {
        return Ok(());
    };
    let args = ["stash", "drop", stash_ref.as_str()];
    crate::git_pr::git_timed_output_required(
        "GitCore.dropStashByHash.drop",
        cwd,
        &args,
        STASH_LIST_TIMEOUT,
        Some("git stash drop failed"),
    )?;
    Ok(())
}

fn checkout(cwd: &str, payload: &Value) -> Result<Option<Value>, WsErr> {
    let _mutation_permit = acquire_repository_mutation(cwd)?;
    let branch = str_arg(payload, "branch")?;
    crate::git_pr::checkout_branch(cwd, branch)?;
    Ok(None)
}

fn create_branch(cwd: &str, payload: &Value) -> Result<Option<Value>, WsErr> {
    require_repo(cwd)?;
    let branch = str_arg(payload, "branch")?;
    let out = crate::git_pr::git_mutation_output(cwd, &["checkout", "-b", branch])
        .map_err(|e| err(format!("failed to spawn git: {}", e.0)))?;
    if !out.succeeded() {
        return Err(err(format!(
            "git checkout -b failed: {}",
            out.stderr.trim().lines().next().unwrap_or("git failed")
        )));
    }
    if payload.get("publish").and_then(Value::as_bool) == Some(true) {
        let out = crate::git_pr::git_mutation_output(cwd, &["push", "-u", "origin", branch])
            .map_err(|e| err(format!("failed to spawn git: {}", e.0)))?;
        if !out.succeeded() {
            return Err(err(format!(
                "git push failed: {}",
                out.stderr.trim().lines().next().unwrap_or("git failed")
            )));
        }
    }
    Ok(None)
}

fn stash_and_checkout(cwd: &str, payload: &Value) -> Result<Option<Value>, WsErr> {
    let _mutation_permit = acquire_repository_mutation(cwd)?;
    let branch = str_arg(payload, "branch")?;
    let stash_before = list_stash_entries(cwd, "GitCore.stashAndCheckout.stashListBefore")?;

    let stash_message = format!("synara: stash before switching to {branch}");
    let push_args = ["stash", "push", "-u", "-m", stash_message.as_str()];
    crate::git_pr::git_timed_output_required(
        "GitCore.stashAndCheckout.stashPush",
        cwd,
        &push_args,
        STASH_MUTATION_TIMEOUT,
        Some("git stash failed"),
    )?;

    let stash_after = list_stash_entries(cwd, "GitCore.stashAndCheckout.stashListAfter")?;
    let stash_before_hashes: std::collections::HashSet<&str> = stash_before
        .iter()
        .map(|(_, hash)| hash.as_str())
        .collect();
    let created_stash = stash_after
        .iter()
        .find(|(_, hash)| !stash_before_hashes.contains(hash.as_str()))
        .cloned()
        .or_else(|| {
            (stash_after.len() > stash_before.len())
                .then(|| stash_after.first().cloned())
                .flatten()
        });

    if let Err(checkout_error) = crate::git_pr::checkout_branch(cwd, branch) {
        if let Some((_, hash)) = &created_stash {
            let apply_args = ["stash", "apply", hash.as_str()];
            let restore_output = crate::git_pr::git_timed_output(
                "GitCore.stashAndCheckout.restoreAfterCheckoutFailure.apply",
                cwd,
                &apply_args,
                STASH_MUTATION_TIMEOUT,
            )?;
            if restore_output.code == 0 {
                let _ = drop_stash_by_hash(cwd, hash);
            }
        }
        return Err(checkout_error);
    }

    let Some((_, hash)) = created_stash else {
        return Ok(None);
    };
    let apply_args = ["stash", "apply", hash.as_str()];
    let apply_output = crate::git_pr::git_timed_output(
        "GitCore.stashAndCheckout.stashApply",
        cwd,
        &apply_args,
        STASH_MUTATION_TIMEOUT,
    )?;
    if apply_output.code == 0 {
        let _ = drop_stash_by_hash(cwd, &hash);
        return Ok(None);
    }

    let _ = crate::git_pr::git_timed_output(
        "GitCore.stashAndCheckout.abortConflictedApply",
        cwd,
        &["reset", "--hard"],
        STASH_MUTATION_TIMEOUT,
    );
    let _ = crate::git_pr::git_timed_output(
        "GitCore.stashAndCheckout.cleanConflictedApply",
        cwd,
        &["clean", "-fd"],
        STASH_MUTATION_TIMEOUT,
    );
    Err(crate::git_pr::git_command_error(
        "GitCore.stashAndCheckout.stashApply",
        cwd,
        &apply_args,
        "Stash could not be applied. Your changes are still saved in the stash.",
    ))
}

fn stash_drop(cwd: &str, payload: &Value) -> Result<Option<Value>, WsErr> {
    let stash_ref = str_arg(payload, "stashRef")?;
    let _mutation_permit = acquire_repository_mutation(cwd)?;
    let args = ["stash", "drop", stash_ref];
    crate::git_pr::git_timed_output_required(
        "GitCore.stashDrop",
        cwd,
        &args,
        STASH_DROP_TIMEOUT,
        Some("git stash drop failed"),
    )?;
    Ok(None)
}

const REMOVE_INDEX_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Mirrors upstream's post-`--git-path` validation: the trimmed path must be
/// non-empty and have `index.lock` as its basename, otherwise it is rejected
/// with the upstream `GitCore.removeIndexLock` command error. Relative paths
/// resolve against `cwd`, matching upstream `path.resolve`.
fn resolve_index_lock_path(cwd: &str, raw_lock_path: &str) -> Result<std::path::PathBuf, WsErr> {
    let raw = raw_lock_path.trim();
    let basename_is_lock = std::path::Path::new(raw)
        .file_name()
        .map(|name| name == std::ffi::OsStr::new("index.lock"))
        .unwrap_or(false);
    if raw.is_empty() || !basename_is_lock {
        return Err(crate::git_pr::git_command_error(
            "GitCore.removeIndexLock",
            cwd,
            &["rev-parse", "--git-path", "index.lock"],
            "Git did not return a valid index lock path.",
        ));
    }
    let path = std::path::Path::new(raw);
    Ok(if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::path::Path::new(cwd).join(path)
    })
}

fn remove_index_lock(cwd: &str) -> Result<Option<Value>, WsErr> {
    let resolve_args = ["rev-parse", "--git-path", "index.lock"];
    let output = crate::git_pr::git_timed_output_required(
        "GitCore.removeIndexLock.resolvePath",
        cwd,
        &resolve_args,
        REMOVE_INDEX_LOCK_TIMEOUT,
        None,
    )?;
    let lock_path = resolve_index_lock_path(cwd, &output.stdout)?;
    // Upstream always attempts the removal so a missing lock surfaces as an
    // error instead of being silently treated as success.
    std::fs::remove_file(&lock_path).map_err(|cause| {
        crate::git_pr::git_command_error(
            "GitCore.removeIndexLock",
            cwd,
            &["rm", &lock_path.to_string_lossy()],
            &cause.to_string(),
        )
    })?;
    Ok(None)
}

fn init(cwd: &str) -> Result<Option<Value>, WsErr> {
    if ok(cwd, &["rev-parse", "--is-inside-work-tree"]) {
        return Ok(None);
    }
    // `git init <dir>` also creates the directory; `-C` requires it to exist.
    let out = Command::new("git")
        .arg("init")
        .arg(cwd)
        .output()
        .map_err(|e| err(format!("failed to spawn git: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(err(format!(
            "git init failed: {}",
            stderr.trim().lines().next().unwrap_or("git failed")
        )));
    }
    Ok(None)
}

pub(crate) fn worktrees_dir() -> String {
    let state = crate::todo::state_dir();
    // state_dir() is `<home>/userdata`; worktrees sit at `<home>/worktrees`.
    match state.strip_suffix("/userdata") {
        Some(home) => format!("{home}/worktrees"),
        None => format!("{state}/worktrees"),
    }
}

const CREATE_DETACHED_WORKTREE_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(30);

fn optional_trimmed_nonempty(payload: &Value, key: &str) -> Result<Option<String>, WsErr> {
    match payload.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Err(err(format!("`{key}` must be a non-empty string")))
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(_) => Err(err(format!("`{key}` must be a string"))),
    }
}

fn emit_worktree_event(
    progress: &mut dyn FnMut(Value),
    progress_id: &Option<String>,
    kind: &str,
    phase: Option<&str>,
    result: Option<Value>,
) {
    let mut event = serde_json::Map::new();
    event.insert(
        "progressId".into(),
        progress_id
            .as_ref()
            .map(|value| json!(value))
            .unwrap_or(Value::Null),
    );
    event.insert("kind".into(), json!(kind));
    if let Some(phase) = phase {
        event.insert("phase".into(), json!(phase));
    }
    if let Some(result) = result {
        event.insert("result".into(), result);
    }
    progress(Value::Object(event));
}

fn generated_detached_worktree_path(cwd: &str, ref_arg: &str) -> Result<String, WsErr> {
    let generated_error = || {
        crate::git_pr::git_command_error(
            "GitCore.createDetachedWorktree",
            cwd,
            &["worktree", "add", "--detach", "<generated>", ref_arg],
            "failed to prepare detached worktree path.",
        )
    };
    let root = std::path::PathBuf::from(worktrees_dir());
    for _ in 0..8 {
        let uuid = crate::os_random::uuid_v4().replace('-', "");
        let short_id: String = uuid.chars().take(4).collect();
        let parent = root.join(&short_id);
        let candidate = parent.join("synara");
        if candidate.exists() {
            continue;
        }
        std::fs::create_dir_all(&parent).map_err(|_| generated_error())?;
        return Ok(candidate.to_string_lossy().to_string());
    }
    let fallback_id = crate::os_random::uuid_v4().replace('-', "");
    let parent = root.join(fallback_id);
    std::fs::create_dir_all(&parent).map_err(|_| generated_error())?;
    Ok(parent.join("synara").to_string_lossy().to_string())
}

// Keep the local branch untouched. A failed fetch can still leave a usable
// tracking ref, but an ahead or diverged checkout must retain its own commits.
fn worktree_upstream(cwd: &str, base: &str) -> Option<String> {
    let branch = if base == "HEAD" { current_branch(cwd)? } else { base.to_owned() };
    let local = format!("refs/heads/{branch}");
    let tracking = stdout(cwd, &[
        "for-each-ref", "--count=1",
        "--format=%(refname)%09%(upstream)%09%(upstream:remotename)%09%(upstream:remoteref)",
        &local,
    ], "git").ok()?;
    let mut fields = tracking.trim_end().split('\t');
    if fields.next()? != local {
        return None;
    }
    let upstream = fields.next()?;
    let key = StatusUpstreamRefreshKey {
        cwd: cwd.to_owned(),
        upstream_ref: upstream.strip_prefix("refs/remotes/")?.to_owned(),
        remote_name: fields.next()?.to_owned(),
        upstream_branch: fields.next()?.strip_prefix("refs/heads/")?.to_owned(),
    };
    if key.remote_name.is_empty() || key.remote_name.starts_with('-') {
        return None;
    }
    fetch_upstream_ref_for_status(&key);
    resolve_commit_object_id(cwd, upstream).ok()
}

/// Upstream `GitCore.createDetachedWorktree`: resolve the ref to a commit,
/// optionally validate and copy working-tree changes, create an optional
/// branch, then add either a detached or branch-backed managed worktree.
pub(crate) fn create_detached_worktree_core(
    cwd: &str,
    payload: &Value,
    progress: &mut dyn FnMut(Value),
) -> Result<Value, WsErr> {
    let ref_arg = str_arg(payload, "ref")?.to_string();
    let progress_id = optional_trimmed_nonempty(payload, "progressId")?;
    let new_branch = optional_trimmed_nonempty(payload, "newBranch")?;
    let explicit_path = optional_trimmed_nonempty(payload, "path")?;
    let copy_from = optional_trimmed_nonempty(payload, "copyChangesFrom")?;
    let upstream = if optional_bool_arg(payload, "startFromUpstream")? {
        worktree_upstream(cwd, &ref_arg)
    } else {
        None
    };

    let resolve_object = format!("{ref_arg}^{{commit}}");
    let resolve_args = [
        "rev-parse",
        "--verify",
        "--end-of-options",
        resolve_object.as_str(),
    ];
    let mut resolved_ref = crate::git_pr::git_default_required(
        "GitCore.createDetachedWorktree.resolveRef",
        cwd,
        &resolve_args,
    )?
    .stdout
    .trim()
    .to_string();

    let use_parallel_checkout = match crate::git_pr::git_timed_output(
        "GitCore.readConfigValue",
        cwd,
        &["config", "--get", "checkout.workers"],
        CREATE_DETACHED_WORKTREE_TIMEOUT,
    ) {
        Ok(output) => output.stdout.trim().is_empty(),
        Err(_) => false,
    };

    if let Some(copy_from) = copy_from.as_deref() {
        let source_args = ["rev-parse", "--verify", "HEAD^{commit}"];
        let source_head = crate::git_pr::git_default_required(
            "GitCore.createDetachedWorktree.resolveCopySource",
            copy_from,
            &source_args,
        )?
        .stdout
        .trim()
        .to_string();
        if source_head != resolved_ref {
            return Err(crate::git_pr::git_command_error(
                "GitCore.createDetachedWorktree",
                cwd,
                &["worktree", "add", "--detach", "<path>", ref_arg.as_str()],
                "Cannot copy checkout changes because the selected ref is not that checkout's HEAD.",
            ));
        }
    }

    if let Some(commit) = upstream.filter(|commit| *commit != resolved_ref) {
        let behind = run(cwd, &["merge-base", "--is-ancestor", &resolved_ref, &commit])?
            .status.success();
        let can_copy = match copy_from.as_deref() {
            None => true,
            Some(source) => stdout(source, &["status", "--porcelain", "--untracked-files=all", "-z"], "git")?
                .split('\0').all(|entry| entry.is_empty() || entry.ends_with('/')),
        };
        if behind && can_copy {
            resolved_ref = commit;
        }
    }
    let worktree_path = match explicit_path {
        Some(path) => path,
        None => generated_detached_worktree_path(cwd, &ref_arg)?,
    };

    if let Some(new_branch) = new_branch.as_deref() {
        emit_worktree_event(
            progress,
            &progress_id,
            "phase_started",
            Some("branch"),
            None,
        );
        let branch_args = ["branch", new_branch, resolved_ref.as_str()];
        crate::git_pr::git_default_required(
            "GitCore.createDetachedWorktree.createBranch",
            cwd,
            &branch_args,
        )?;
    }

    emit_worktree_event(
        progress,
        &progress_id,
        "phase_started",
        Some("worktree"),
        None,
    );
    let mut add_args: Vec<&str> = Vec::new();
    if use_parallel_checkout {
        add_args.extend(["-c", "checkout.workers=0"]);
    }
    add_args.extend(["worktree", "add"]);
    if let Some(new_branch) = new_branch.as_deref() {
        add_args.push(worktree_path.as_str());
        add_args.push(new_branch);
    } else {
        add_args.push("--detach");
        add_args.push(worktree_path.as_str());
        add_args.push(resolved_ref.as_str());
    }
    if let Err(error) = crate::git_pr::git_mutation_required(
        "GitCore.createDetachedWorktree",
        cwd,
        &add_args,
        None,
    ) {
        if let Some(new_branch) = new_branch.as_deref() {
            let branch_args = ["branch", "-D", new_branch];
            let _ = crate::git_pr::git_timed_output(
                "GitCore.createDetachedWorktree.rollbackBranch",
                cwd,
                &branch_args,
                CREATE_DETACHED_WORKTREE_TIMEOUT,
            );
        }
        return Err(error);
    }

    if let Some(copy_from) = copy_from.as_deref() {
        emit_worktree_event(
            progress,
            &progress_id,
            "phase_started",
            Some("copy-changes"),
            None,
        );
        if let Err(error) = crate::git_pr::copy_checkout_changes(copy_from, &worktree_path) {
            if crate::git_pr::detach_worktree_links(&worktree_path).is_ok() {
                let remove_args = ["worktree", "remove", "--force", worktree_path.as_str()];
                let _ = crate::git_pr::git_timed_output(
                    "GitCore.createDetachedWorktree.rollback",
                    cwd,
                    &remove_args,
                    CREATE_DETACHED_WORKTREE_TIMEOUT,
                );
            }
            if let Some(new_branch) = new_branch.as_deref() {
                let branch_args = ["branch", "-D", new_branch];
                let _ = crate::git_pr::git_timed_output(
                    "GitCore.createDetachedWorktree.rollbackBranch",
                    cwd,
                    &branch_args,
                    CREATE_DETACHED_WORKTREE_TIMEOUT,
                );
            }
            return Err(error);
        }
    }

    let result = json!({
        "worktree": {
            "path": worktree_path,
            "ref": resolved_ref,
            "branch": new_branch,
        }
    });
    emit_worktree_event(
        progress,
        &progress_id,
        "completed",
        None,
        Some(result.clone()),
    );
    Ok(result)
}

fn create_detached_worktree(cwd: &str, payload: &Value) -> Result<Value, WsErr> {
    let _mutation_permit = acquire_repository_mutation(cwd)?;
    create_detached_worktree_core(cwd, payload, &mut |_| {})
}

pub(crate) fn create_detached_worktree_streaming(
    cwd: &str,
    payload: &Value,
    progress: &mut dyn FnMut(Value),
) -> Result<Value, WsErr> {
    let _mutation_permit = acquire_repository_mutation(cwd)?;
    create_detached_worktree_core(cwd, payload, progress)
}

fn create_worktree(cwd: &str, payload: &Value) -> Result<Value, WsErr> {
    require_repo(cwd)?;
    let branch = str_arg(payload, "branch")?;
    if branch.starts_with('-') {
        return Err(err("invalid `branch`"));
    }
    let path = payload
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            let safe: String = branch
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '-'
                    }
                })
                .collect();
            let repo = std::path::Path::new(cwd)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("repo");
            format!("{}/{repo}/{safe}", worktrees_dir())
        });
    let new_branch = payload
        .get("newBranch")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut args: Vec<&str> = vec!["worktree", "add"];
    if let Some(nb) = new_branch {
        args.push("-b");
        args.push(nb);
    }
    args.push(&path);
    args.push(branch);
    let out = crate::git_pr::git_mutation_output(cwd, &args)
        .map_err(|e| err(format!("git worktree add failed: {}", e.0)))?;
    if !out.succeeded() {
        return Err(err(format!(
            "git worktree add failed: {}",
            out.stderr.trim().lines().next().unwrap_or("git failed")
        )));
    }
    let checked_out = stdout(&path, &["branch", "--show-current"], "git")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| new_branch.unwrap_or(branch).to_string());
    Ok(json!({
        "worktree": {
            "path": path,
            "branch": checked_out,
        }
    }))
}

fn optional_bool_arg(payload: &Value, key: &str) -> Result<bool, WsErr> {
    match payload.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(err(format!("`{key}` must be a boolean"))),
    }
}

fn archive_cleanup_arg(payload: &Value) -> Result<Option<(String, i64)>, WsErr> {
    match payload.get("archiveCleanup") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => {
            let thread_id = map
                .get("threadId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| err("`archiveCleanup.threadId` must be a non-empty string"))?
                .to_string();
            let archive_sequence = map
                .get("archiveSequence")
                .and_then(Value::as_i64)
                .filter(|value| *value >= 0)
                .ok_or_else(|| {
                    err("`archiveCleanup.archiveSequence` must be a non-negative integer")
                })?;
            Ok(Some((thread_id, archive_sequence)))
        }
        Some(_) => Err(err("`archiveCleanup` must be an object")),
    }
}

const TEMP_WORKTREE_BRANCH_PATTERN_TOKEN_LEN: usize = 8;
const PRE_CUTOVER_WORKTREE_NAMESPACE_HASHES: [u64; 2] = [
    0x8559131d2c062cf0,
    0xd53b4ab95395e345,
];

fn worktree_namespace_hash(value: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for unit in value.encode_utf16() {
        hash ^= unit as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn is_temporary_worktree_branch(branch: &str) -> bool {
    let normalized = branch.trim().to_lowercase();
    let Some((namespace, token)) = normalized.split_once('/') else {
        return false;
    };
    let mut chars = namespace.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    if !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') {
        return false;
    }
    let token_ok = token.len() == TEMP_WORKTREE_BRANCH_PATTERN_TOKEN_LEN
        && token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !token_ok {
        return false;
    }
    namespace == "synara"
        || PRE_CUTOVER_WORKTREE_NAMESPACE_HASHES.contains(&worktree_namespace_hash(namespace))
}

fn absolute_lexical_path(path: &std::path::Path) -> std::path::PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn canonicalize_removed_path(path: &std::path::Path) -> std::path::PathBuf {
    let resolved = absolute_lexical_path(path);
    if let Ok(real) = std::fs::canonicalize(&resolved) {
        return real;
    }
    if let (Some(parent), Some(name)) = (resolved.parent(), resolved.file_name()) {
        if let Ok(real_parent) = std::fs::canonicalize(parent) {
            return real_parent.join(name);
        }
    }
    resolved
}

pub(crate) fn is_managed_worktree_path_canonical(worktrees_dir: &str, worktree_path: &str) -> bool {
    let Ok(real_dir) = std::fs::canonicalize(worktrees_dir) else {
        return false;
    };
    let canonical = canonicalize_removed_path(std::path::Path::new(worktree_path));
    match canonical.strip_prefix(&real_dir) {
        Ok(relative) => !relative.as_os_str().is_empty(),
        Err(_) => false,
    }
}

fn discard_empty_managed_worktree_parent(worktrees_dir: &str, worktree_path: &str) {
    let resolved = absolute_lexical_path(std::path::Path::new(worktree_path));
    let Some(parent) = resolved.parent() else {
        return;
    };
    let Some(grandparent) = parent.parent() else {
        return;
    };
    if canonicalize_removed_path(grandparent) != canonicalize_removed_path(std::path::Path::new(worktrees_dir))
    {
        return;
    }
    let Ok(mut entries) = std::fs::read_dir(parent) else {
        return;
    };
    if entries.next().is_some() {
        return;
    }
    let _ = std::fs::remove_dir(parent);
}

/// Upstream wsRpc `validateArchiveWorktreeRemoval`: automatic archive cleanup
/// must revalidate the exact archived event, session stop, managed location,
/// branch presence, and ownership before touching any filesystem state.
fn validate_archive_worktree_removal(
    conn: &rusqlite::Connection,
    thread_id: &str,
    archive_sequence: i64,
    worktree_path: &str,
    worktrees_dir: &str,
) -> Result<(), WsErr> {
    let event_payload: Option<String> = conn
        .query_row(
            "SELECT payload_json FROM orchestration_events \
             WHERE aggregate_kind = 'thread' AND stream_id = ?1 AND sequence = ?2 \
               AND event_type = 'thread.archived'",
            rusqlite::params![thread_id, archive_sequence],
            |row| row.get(0),
        )
        .ok();
    let archived_at = event_payload
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|value| value.get("archivedAt").and_then(Value::as_str).map(str::to_string))
        .filter(|value| !value.is_empty());
    let Some(archived_at) = archived_at else {
        return Err(err("Archive cleanup is no longer safe for this task."));
    };

    let shell: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT t.archived_at, s.status FROM projection_threads t \
             LEFT JOIN projection_thread_sessions s ON s.thread_id = t.thread_id \
             WHERE t.thread_id = ?1",
            rusqlite::params![thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok();
    let Some((shell_archived_at, session_status)) = shell else {
        return Err(err("Archive cleanup is no longer safe for this task."));
    };
    if shell_archived_at.as_deref() != Some(archived_at.as_str())
        || matches!(session_status.as_deref(), Some(status) if status != "stopped")
    {
        return Err(err("Archive cleanup is no longer safe for this task."));
    }

    if !is_managed_worktree_path_canonical(worktrees_dir, worktree_path) {
        return Err(err("Archive cleanup only removes managed worktrees."));
    }

    let branch_output = crate::git_pr::git_timed_output(
        "GitCore.readBranchContext.branch",
        worktree_path,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        std::time::Duration::from_secs(5),
    );
    let has_branch = matches!(
        &branch_output,
        Ok(output) if output.code == 0 && !output.stdout.trim().is_empty()
    );
    if !has_branch {
        return Err(err("Archive cleanup kept a worktree without a branch."));
    }

    verify_worktree_owner(conn, thread_id, worktree_path)?;
    // Archive's terminal reactor is asynchronous. Close only sessions opened
    // before this archive event, preserving a newer restored one.
    crate::terminal::close_thread_sessions_opened_at_or_before(thread_id, &archived_at)
        .map_err(|error| err(format!("Failed to close archived thread terminals: {}", error.0)))?;

    let current_archived: Option<Option<String>> = conn
        .query_row(
            "SELECT archived_at FROM projection_threads WHERE thread_id = ?1",
            rusqlite::params![thread_id],
            |row| row.get(0),
        )
        .ok();
    match current_archived {
        Some(value) if value.as_deref() == Some(archived_at.as_str()) => Ok(()),
        _ => Err(err("The task was restored during archive cleanup.")),
    }
}

pub(crate) fn verify_worktree_owner(
    conn: &rusqlite::Connection,
    thread_id: &str,
    worktree_path: &str,
) -> Result<(), WsErr> {
    let target = std::fs::canonicalize(worktree_path)
        .map_err(|_| err("Archive cleanup is no longer safe for this task."))?;
    let owners_error = || err("Another task still refers to this worktree.");
    let mut stmt = conn
        .prepare(
            "SELECT thread_id, worktree_path, associated_worktree_path FROM projection_threads",
        )
        .map_err(|_| owners_error())?;
    let mut rows = stmt.query([]).map_err(|_| owners_error())?;
    let mut target_owns_path = false;
    while let Some(row) = rows.next().map_err(|_| owners_error())? {
        let owner_thread_id: String = row.get(0).map_err(|_| owners_error())?;
        let recorded_worktree: Option<String> = row.get(1).ok();
        let recorded_associated: Option<String> = row.get(2).ok();
        for recorded in [recorded_worktree, recorded_associated] {
            let Some(recorded) = recorded else {
                continue;
            };
            if recorded.is_empty() {
                continue;
            }
            if canonicalize_removed_path(std::path::Path::new(recorded.trim())) != target {
                continue;
            }
            if owner_thread_id != thread_id {
                return Err(owners_error());
            }
            target_owns_path = true;
        }
    }
    if !target_owns_path {
        return Err(owners_error());
    }
    Ok(())
}

fn remove_worktree_error(cwd: &str, args: &[&str], inner_message: &str) -> WsErr {
    crate::git_pr::git_command_error(
        "GitCore.removeWorktree",
        cwd,
        args,
        &format!(
            "git {} failed (cwd: {cwd}): {inner_message}",
            args.join(" ")
        ),
    )
}

fn read_temporary_worktree_branch(path: &str) -> Option<(String, String)> {
    let branch_output = crate::git_pr::git_timed_output(
        "GitCore.removeWorktree.readBranch",
        path,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        std::time::Duration::from_secs(5),
    )
    .ok()?;
    if branch_output.code != 0 {
        return None;
    }
    let branch = branch_output.stdout.trim();
    if branch.is_empty() || !is_temporary_worktree_branch(branch) {
        return None;
    }
    let head_ref = format!("refs/heads/{branch}");
    let head_output = crate::git_pr::git_timed_output(
        "GitCore.removeWorktree.readBranchHead",
        path,
        &["rev-parse", "--verify", head_ref.as_str()],
        std::time::Duration::from_secs(5),
    )
    .ok()?;
    if head_output.code != 0 {
        return None;
    }
    Some((branch.to_string(), head_output.stdout.trim().to_string()))
}

fn remove_worktree(cwd: &str, payload: &Value) -> Result<Option<Value>, WsErr> {
    let _mutation_permit = acquire_repository_mutation(cwd)?;
    let path = str_arg(payload, "path")?.to_string();
    let requested_force = optional_bool_arg(payload, "force")?;
    let requested_reclaim = optional_bool_arg(payload, "reclaimTemporaryBranch")?;
    let archive_cleanup = archive_cleanup_arg(payload)?;

    if let Some((thread_id, archive_sequence)) = archive_cleanup.as_ref() {
        let conn = crate::orchestration_engine::open_state_rw()?;
        validate_archive_worktree_removal(
            &conn,
            thread_id,
            *archive_sequence,
            &path,
            &worktrees_dir(),
        )?;
    }

    // Automatic archive cleanup preserves recovery data and is never forced.
    let force = if archive_cleanup.is_some() {
        false
    } else {
        requested_force
    };
    let reclaim = if archive_cleanup.is_some() {
        false
    } else {
        requested_reclaim
    };

    // Resolve the branch and its HEAD before removal: afterwards the worktree
    // checkout is gone and can no longer answer. Only temporary synara/*
    // branches qualify; detached HEADs and user-named branches resolve to none.
    let temporary_branch = if reclaim {
        read_temporary_worktree_branch(&path)
    } else {
        None
    };

    crate::git_pr::detach_worktree_links(&path)?;

    let mut args: Vec<&str> = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(path.as_str());
    match crate::git_pr::git_timed_output(
        "GitCore.removeWorktree",
        cwd,
        &args,
        std::time::Duration::from_secs(15),
    ) {
        Ok(output) if output.code == 0 => {}
        Ok(output) => {
            let stderr = output.stderr.trim();
            let detail = if stderr.is_empty() {
                "git worktree remove failed".to_string()
            } else {
                stderr.to_string()
            };
            let inner =
                crate::git_pr::git_command_error("GitCore.removeWorktree", cwd, &args, &detail);
            return Err(remove_worktree_error(cwd, &args, &inner.0));
        }
        Err(inner) => return Err(remove_worktree_error(cwd, &args, &inner.0)),
    }

    // Drop administrative entries for worktrees whose directories vanished out
    // of band. Removal already succeeded; prune failures are never surfaced.
    let _ = crate::git_pr::git_timed_output(
        "GitCore.removeWorktree.prune",
        cwd,
        &["worktree", "prune"],
        std::time::Duration::from_secs(10),
    );

    if let Some((branch, head)) = temporary_branch {
        // Compare-and-delete against the HEAD observed before removal so a
        // concurrent repoint keeps its commits; cleanup failures never fail
        // the removal.
        let ref_name = format!("refs/heads/{branch}");
        let _ = crate::git_pr::git_timed_output(
            "GitCore.removeWorktree.reclaimBranch",
            cwd,
            &["update-ref", "-d", ref_name.as_str(), head.as_str()],
            std::time::Duration::from_secs(10),
        );
    }

    let worktree_root = worktrees_dir();
    if is_managed_worktree_path_canonical(&worktree_root, &path) {
        discard_empty_managed_worktree_parent(&worktree_root, &path);
    }

    Ok(None)
}

pub(crate) fn summarize_diff(
    payload: &Value,
    cancel: Option<crate::process_command::CliCancellationToken>,
) -> Result<Value, WsErr> {
    let cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .ok_or_else(|| err("git.summarizeDiff requires cwd"))?;
    let scope = payload
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("workingTree");
    if scope == "ref" {
        return Err(err(
            "A branch or commit is required to compare the working tree against.",
        ));
    }
    let diff_input = json!({"scope": scope});
    let diff = read_working_tree_diff(cwd, &diff_input)?;
    let patch = diff.get("patch").and_then(Value::as_str).unwrap_or("");
    if patch.is_empty() {
        return Err(err("Cannot summarize an empty diff."));
    }
    if diff.get("truncated").and_then(Value::as_bool) == Some(true) {
        return Err(err(
            "Cannot summarize a truncated diff. Narrow the changes and try again.",
        ));
    }
    let prompt = crate::textgen::build_diff_summary_prompt(patch);
    let schema = json!({
        "type": "object",
        "properties": {"summary": {"type": "string"}},
        "required": ["summary"],
        "additionalProperties": false,
    });
    let generation_payload = crate::git_pr::configured_git_textgen_payload(payload);
    let structured = crate::textgen::generate_json(
        &prompt,
        &schema,
        &generation_payload,
        cancel,
    )?;
    let raw = structured
        .get("summary")
        .and_then(Value::as_str)
        .ok_or_else(|| err("Diff summary generation returned invalid structured output."))?;
    Ok(json!({"summary": crate::textgen::sanitize_diff_summary(raw)}))
}

/// `Ok(None)` = `Schema.Void` success (no `value` key on the wire exit).
pub fn handle(tag: &str, payload: &Value) -> Result<Option<Value>, WsErr> {
    match tag {
        "git.status" => git_status(&cwd_of(payload)?).map(Some),
        "git.githubRepository" => github_repository(&cwd_of(payload)?).map(Some),
        "git.summarizeDiff" => summarize_diff(payload, None).map(Some),
        "git.readWorkingTreeDiff" => {
            let cwd = cwd_of(payload)?;
            let mut result = read_working_tree_diff(&cwd, payload)?;
            if payload["includeBranch"] == true {
                let branch = stdout(&cwd, &["branch", "--show-current"], "git branch")?;
                result["branch"] = json!(branch.trim());
            }
            Ok(Some(result))
        }
        "git.blameLine" => blame_line(&cwd_of(payload)?, payload).map(Some),
        "git.readFileAtRev" => read_file_at_rev(&cwd_of(payload)?, payload).map(Some),
        "git.workingTreeDiffStats" => working_tree_diff_stats(&cwd_of(payload)?, payload).map(Some),
        "git.listBranches" => list_branches(&cwd_of(payload)?).map(Some),
        "git.listRecentCommits" => list_recent_commits(&cwd_of(payload)?, payload).map(Some),
        "git.listCommitHistory" => list_commit_history(&cwd_of(payload)?, payload).map(Some),
        "git.readCommitDiff" => read_commit_diff(&cwd_of(payload)?, payload).map(Some),
        "git.stashInfo" => stash_info(&cwd_of(payload)?).map(Some),
        "git.pull" => pull(&cwd_of(payload)?).map(Some),
        "git.init" => init(&cwd_of(payload)?),
        "git.stageFiles" => stage_files(&cwd_of(payload)?, payload, false).map(Some),
        "git.unstageFiles" => stage_files(&cwd_of(payload)?, payload, true).map(Some),
        "git.checkout" => checkout(&cwd_of(payload)?, payload),
        "git.createBranch" => create_branch(&cwd_of(payload)?, payload),
        "git.stashAndCheckout" => stash_and_checkout(&cwd_of(payload)?, payload),
        "git.stashDrop" => stash_drop(&cwd_of(payload)?, payload),
        "git.removeIndexLock" => remove_index_lock(&cwd_of(payload)?),
        "git.createWorktree" => create_worktree(&cwd_of(payload)?, payload).map(Some),
        "git.createDetachedWorktree" => {
            create_detached_worktree(&cwd_of(payload)?, payload).map(Some)
        }
        "git.removeWorktree" => remove_worktree(&cwd_of(payload)?, payload),
        _ => Err(err(format!("unhandled git tag {tag}"))),
    }
}

#[cfg(test)]
mod commit_history_tests {
    use super::*;

    #[test]
    fn patch_accumulator_separates_segments_and_marks_truncation() {
        let newline = 10u8;
        let mut second = b"second".to_vec();
        second.push(newline);
        let mut expected_bytes = b"first".to_vec();
        expected_bytes.push(newline);
        expected_bytes.extend_from_slice(&second);
        let expected = String::from_utf8(expected_bytes).unwrap();

        let mut accumulator = PatchAccumulator::new();
        accumulator.append(b"first", false, 20);
        accumulator.append(&second, false, 20);
        let value = accumulator.finish();
        assert_eq!(value.get("patch").and_then(Value::as_str), Some(expected.as_str()));
        assert_eq!(value.get("truncated").and_then(Value::as_bool), Some(false));

        let mut truncated = PatchAccumulator::new();
        truncated.append(b"abcdef", true, 4);
        let value = truncated.finish();
        assert_eq!(value.get("patch").and_then(Value::as_str), Some("abcd"));
        assert_eq!(value.get("truncated").and_then(Value::as_bool), Some(true));
    }

    #[test]
    fn utf8_prefix_never_splits_a_codepoint() {
        let euro = "€".as_bytes();
        assert!(truncate_utf8_prefix_bytes(euro, 2).is_empty());
        assert_eq!(truncate_utf8_prefix_bytes(euro, 3), euro);
    }

    #[test]
    fn workspace_relative_path_validation_matches_upstream() {
        let backslash = char::from(92);
        let windows_relative = format!("nested{}file.txt", backslash);
        let unc_path = format!("{}{}server{}share", backslash, backslash, backslash);
        assert!(workspace_relative_path_safe("src/main.rs"));
        assert!(workspace_relative_path_safe(&windows_relative));
        assert!(!workspace_relative_path_safe(""));
        assert!(!workspace_relative_path_safe("../outside"));
        assert!(!workspace_relative_path_safe("./local"));
        assert!(!workspace_relative_path_safe("/absolute"));
        assert!(!workspace_relative_path_safe("C:/absolute"));
        assert!(!workspace_relative_path_safe(&unc_path));
    }

    #[test]
    fn gitlink_addition_parser_reads_raw_z_records() {
        let object = "9b0d6e7d2b6fea685ca530b22246c3e22fb055f7";
        let mut raw = format!(":000000 160000 0000000000000000000000000000000000000000 {object} A").into_bytes();
        raw.push(0);
        raw.extend_from_slice(b"modules/lib");
        raw.push(0);
        raw.extend_from_slice(b":000000 100644 0000000000000000000000000000000000000000 a009d0b65c339b4c8a12901a423f20e8df289fb4 A");
        raw.push(0);
        raw.extend_from_slice(b"regular.txt");
        raw.push(0);
        assert_eq!(
            parse_gitlink_additions(&raw),
            vec![(object.to_string(), "modules/lib".to_string())]
        );
    }

    #[test]
    fn numstat_z_parser_handles_renames_binary_and_dedupes_paths() {
        let mut raw = b"3\t2\tfile.txt".to_vec();
        raw.push(0);
        raw.extend_from_slice(b"1\t1\t");
        raw.push(0);
        raw.extend_from_slice(b"old-name.txt");
        raw.push(0);
        raw.extend_from_slice(b"new-name.txt");
        raw.push(0);
        raw.extend_from_slice(b"-\t-\tblob.bin");
        raw.push(0);
        let entries = parse_numstat_entries_z(&raw);
        assert_eq!(
            entries,
            vec![
                ("file.txt".to_string(), 3, 2),
                ("new-name.txt".to_string(), 1, 1),
                ("blob.bin".to_string(), 0, 0),
            ]
        );

        let mut duplicate = b"4\t1\tfile.txt".to_vec();
        duplicate.push(0);
        let (additions, deletions, file_count) =
            summarize_numstat_outputs_z(&[raw.clone(), duplicate]);
        assert_eq!((additions, deletions, file_count), (8, 4, 3));
    }

    #[test]
    fn porcelain_v2_status_parser_matches_upstream_records() {
        let output = concat!(
            "# branch.oid 966113ea823ee1bbf0b95f9a83e75d20b293ff5c\0",
            "# branch.head feature\0",
            "# branch.upstream origin/feature\0",
            "# branch.ab +3 -2\0",
            "1 .M N... 100644 100644 100644 78981922613b2afb6025042ff6bd878ac1994e85 78981922613b2afb6025042ff6bd878ac1994e85 modified file.txt\0",
            "2 R. N... 100644 100644 100644 78981922613b2afb6025042ff6bd878ac1994e85 78981922613b2afb6025042ff6bd878ac1994e85 R100 renamed file.txt\0",
            "old file.txt\0",
            "? untracked-dir/\0",
        );
        let parsed = parse_git_status_porcelain(output);
        assert_eq!(parsed.branch.as_deref(), Some("feature"));
        assert_eq!(parsed.upstream_ref.as_deref(), Some("origin/feature"));
        assert_eq!(parsed.ahead_count, 3);
        assert_eq!(parsed.behind_count, 2);
        assert!(parsed.has_working_tree_changes);
        assert!(!parsed.has_tracked_deletion);
        assert!(parsed.has_untracked_directory);
        assert!(parsed
            .changed_files_without_numstat
            .contains("modified file.txt"));
        assert!(parsed
            .changed_files_without_numstat
            .contains("renamed file.txt"));
        assert!(!parsed
            .changed_files_without_numstat
            .contains("old file.txt"));
        assert!(parsed
            .untracked_files_without_numstat
            .contains("untracked-dir/"));

        let deleted = parse_git_status_porcelain("1 D. N... 100644 000000 000000 0000000000000000000000000000000000000000 0000000000000000000000000000000000000000 deleted.txt\0");
        assert!(deleted.has_tracked_deletion);
        assert_eq!(parse_branch_ab("+5 -7"), Some((5, 7)));
        assert_eq!(count_text_file_lines(b"one\ntwo\n"), 2);
        assert_eq!(count_text_file_lines(b"one\ntwo"), 2);
        assert_eq!(count_text_file_lines(b"one\0two\n"), 0);
    }

    #[test]
    fn blame_porcelain_parser_matches_upstream_contract() {
        let sha = "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d";
        let output = format!(
            "{sha} 12 12 1\nauthor Ada Lovelace\nauthor-mail <ada@example.com>\nauthor-time 1700000000\nsummary Teach the engine to count\nfilename src/engine.rs\n\tauthor Fake Author\n"
        );
        let parsed = parse_git_blame_porcelain(&output).expect("committed blame");
        assert_eq!(parsed["sha"], sha);
        assert_eq!(parsed["shortSha"], "1a2b3c4");
        assert_eq!(parsed["author"], "Ada Lovelace");
        assert_eq!(parsed["authorEmail"], "ada@example.com");
        assert_eq!(parsed["authorTime"], "2023-11-14T22:13:20.000Z");
        assert_eq!(parsed["summary"], "Teach the engine to count");
        assert_eq!(parsed["uncommitted"], false);

        let zero = "0".repeat(40);
        let output = format!(
            "{zero} 4 4 1\nauthor Not Committed Yet\nauthor-mail <not.committed.yet>\nauthor-time 1700000100\nsummary Version of file from file\n\tpending\n"
        );
        let parsed = parse_git_blame_porcelain(&output).expect("uncommitted blame");
        assert_eq!(parsed["shortSha"], "");
        assert_eq!(parsed["summary"], "");
        assert_eq!(parsed["author"], "Not Committed Yet");
        assert_eq!(parsed["uncommitted"], true);

        let sha256 = "a".repeat(64);
        let output = format!("{sha256} 2 2 1\nauthor Ada\nauthor-time not-a-number\n\tvalue\n");
        let parsed = parse_git_blame_porcelain(&output).expect("sha256 blame");
        assert_eq!(parsed["sha"], sha256);
        assert_eq!(parsed["authorTime"], "");
        assert!(parse_git_blame_porcelain("fatal: no such path\n").is_none());
    }

    #[test]
    fn commit_ref_decorations_map_head_branch_remote_and_tag() {
        let refs = parse_commit_ref_decorations(
            "HEAD -> refs/heads/main, refs/remotes/origin/main, tag: refs/tags/v1.0.0",
        );
        assert!(
            refs.iter()
                .any(|r| r["kind"] == "head" && r["name"] == "HEAD")
        );
        assert!(
            refs.iter()
                .any(|r| r["kind"] == "branch" && r["name"] == "main" && r["checkedOut"] == true)
        );
        assert!(
            refs.iter()
                .any(|r| r["kind"] == "remote" && r["name"] == "origin/main")
        );
        assert!(
            refs.iter()
                .any(|r| r["kind"] == "tag" && r["name"] == "v1.0.0")
        );
    }

    #[test]
    fn commit_history_parser_reads_parents_and_separator_in_subject() {
        let f = COMMIT_HISTORY_FIELD_SEPARATOR;
        let r = COMMIT_HISTORY_RECORD_SEPARATOR;
        let sha = "a".repeat(40);
        let parent = "b".repeat(40);
        let output = format!(
            "{sha}{f}aaaaaaa{f}{parent}{f}A{f}a@x{f}2026-01-01T00:00:00Z{f}HEAD -> refs/heads/main{f}subject{f}tail{r}"
        );
        let commits = parse_commit_history_log(&output);
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0]["parents"][0], parent);
        assert_eq!(commits[0]["subject"], format!("subject{f}tail"));
    }

    #[test]
    fn commit_detail_parser_prefers_full_body() {
        let f = COMMIT_HISTORY_FIELD_SEPARATOR;
        let r = COMMIT_HISTORY_RECORD_SEPARATOR;
        let sha = "a".repeat(40);
        let output = format!(
            "{sha}{f}aaaaaaa{f}{f}A{f}a@x{f}2026-01-01T00:00:00Z{f}{f}Subject{f}Subject\n\nBody{r}"
        );
        let (commit, message) = parse_commit_detail_log(&output).unwrap();
        assert_eq!(commit["subject"], "Subject");
        assert_eq!(message, "Subject\n\nBody");
    }
}

#[cfg(test)]
mod repository_mutation_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "synara-mutation-{label}-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn wait_for_count(key: &str, expected: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if repository_mutation_count_for_test(key) == Some(expected) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!(
            "mutation count for {key} did not reach {expected}: {:?}",
            repository_mutation_count_for_test(key)
        );
    }

    #[test]
    fn mutation_key_uses_shared_common_dir_for_linked_worktrees() {
        let root = temp_dir("common-root");
        let worktree = root.with_file_name(format!(
            "{}-wt",
            root.file_name().unwrap().to_string_lossy()
        ));
        let git = |cwd: &std::path::Path, args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&root, &["init", "-b", "main"]);
        git(&root, &["config", "user.name", "Mutation Test"]);
        git(&root, &["config", "user.email", "mutation@example.test"]);
        std::fs::write(root.join("base.txt"), "base\n").unwrap();
        git(&root, &["add", "base.txt"]);
        git(&root, &["commit", "-m", "initial"]);
        git(&root, &["worktree", "add", "-b", "linked", worktree.to_str().unwrap()]);

        assert_eq!(
            resolve_repository_mutation_key(root.to_str().unwrap()),
            resolve_repository_mutation_key(worktree.to_str().unwrap())
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&worktree);
    }

    #[test]
    fn github_repository_uses_upstream_remote_preference_order() {
        let root = temp_dir("github-repository");
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "GitHub Repository Test"]);
        git(&["config", "user.email", "github-repository@example.test"]);
        std::fs::write(root.join("base.txt"), "base\n").unwrap();
        git(&["add", "base.txt"]);
        git(&["commit", "-m", "initial"]);
        git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/platform.git",
        ]);
        git(&[
            "remote",
            "add",
            "upstream",
            "git@github.com:acme/widgets.git",
        ]);
        git(&["config", "branch.main.remote", "upstream"]);

        let value = github_repository(root.to_str().unwrap()).unwrap();
        assert_eq!(value["repository"]["nameWithOwner"], "acme/widgets");
        assert_eq!(value["repository"]["url"], "https://github.com/acme/widgets");
        let repositories = value["repositories"].as_array().unwrap();
        assert_eq!(repositories.len(), 2);
        assert_eq!(repositories[0]["nameWithOwner"], "acme/widgets");
        assert_eq!(repositories[1]["nameWithOwner"], "acme/platform");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mutation_permits_are_exclusive_and_reused_after_drop() {
        let cwd = temp_dir("exclusive");
        let cwd_string = cwd.to_string_lossy().to_string();
        let key = resolve_repository_mutation_key(&cwd_string);
        let first = acquire_repository_mutation(&cwd_string).unwrap();
        let (tx, rx) = mpsc::channel();
        let thread_cwd = cwd_string.clone();
        let waiter = std::thread::spawn(move || {
            let permit = acquire_repository_mutation(&thread_cwd).unwrap();
            tx.send(()).unwrap();
            drop(permit);
        });
        wait_for_count(&key, 2);
        std::thread::sleep(Duration::from_millis(100));
        assert!(rx.try_recv().is_err(), "second mutation acquired while first was held");
        drop(first);
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        waiter.join().unwrap();
        assert_eq!(repository_mutation_count_for_test(&key), None);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn mutation_queue_rejects_the_sixty_fifth_waiter() {
        let cwd = temp_dir("capacity");
        let cwd_string = cwd.to_string_lossy().to_string();
        let key = resolve_repository_mutation_key(&cwd_string);
        let first = acquire_repository_mutation(&cwd_string).unwrap();
        let mut waiters = Vec::new();
        for _ in 0..(MAX_QUEUED_REPOSITORY_MUTATIONS - 1) {
            let thread_cwd = cwd_string.clone();
            waiters.push(std::thread::spawn(move || {
                acquire_repository_mutation(&thread_cwd).map(|permit| drop(permit))
            }));
        }
        wait_for_count(&key, MAX_QUEUED_REPOSITORY_MUTATIONS);
        let error = match acquire_repository_mutation(&cwd_string) {
            Ok(permit) => {
                drop(permit);
                panic!("mutation queue accepted the sixty-fifth waiter")
            }
            Err(error) => error,
        };
        assert!(
            error.0.contains("Repository mutation queue is full."),
            "unexpected error: {}",
            error.0
        );
        drop(first);
        for waiter in waiters {
            waiter.join().unwrap().unwrap();
        }
        assert_eq!(repository_mutation_count_for_test(&key), None);
        let _ = std::fs::remove_dir_all(&cwd);
    }
}

#[cfg(test)]
mod checkout_stash_mutation_tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn temp_path(tag: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "synara-csm-{tag}-{}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    fn init_repo(tag: &str) -> PathBuf {
        let dir = temp_path(tag);
        git(&dir, &["init", "-q", "-b", "main"]);
        git(&dir, &["config", "user.name", "Checkout Stash Test"]);
        git(&dir, &["config", "user.email", "csm@example.test"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "seed"]);
        dir
    }

    #[test]
    fn checkout_handler_resolves_local_remote_and_tracking_branches() {
        let repo = init_repo("checkout");
        let cwd = repo.to_str().unwrap();
        git(&repo, &["branch", "feature"]);

        let result =
            handle("git.checkout", &json!({"cwd": cwd, "branch": "feature"})).unwrap();
        assert!(result.is_none());
        assert_eq!(git(&repo, &["branch", "--show-current"]).trim(), "feature");

        let error = handle(
            "git.checkout",
            &json!({"cwd": cwd, "branch": "missing-branch"}),
        )
        .unwrap_err();
        assert!(
            error
                .0
                .starts_with("Git command failed in GitCore.checkoutBranch.checkout: "),
            "{}",
            error.0
        );
        assert!(error.0.contains("missing-branch"), "{}", error.0);
        assert!(error.0.contains(cwd), "{}", error.0);
        assert_eq!(git(&repo, &["branch", "--show-current"]).trim(), "feature");

        let remote = temp_path("checkout-remote");
        git(&remote, &["init", "--bare"]);
        let remote_repo = init_repo("checkout-remote-repo");
        let remote_cwd = remote_repo.to_str().unwrap();
        git(
            &remote_repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(&remote_repo, &["push", "-q", "-u", "origin", "main"]);
        git(&remote_repo, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(remote_repo.join("feature.txt"), "feature\n").unwrap();
        git(&remote_repo, &["add", "-A"]);
        git(&remote_repo, &["commit", "-q", "-m", "feature"]);
        let feature_sha = git(&remote_repo, &["rev-parse", "HEAD"]).trim().to_string();
        git(&remote_repo, &["push", "-q", "-u", "origin", "feature"]);
        git(&remote_repo, &["checkout", "-q", "main"]);
        git(&remote_repo, &["branch", "-D", "feature"]);

        // Remote-tracking branch with no local branch or local tracking branch
        // uses `--track` and lets git derive the local branch name.
        handle(
            "git.checkout",
            &json!({"cwd": remote_cwd, "branch": "origin/feature"}),
        )
        .unwrap();
        assert_eq!(
            git(&remote_repo, &["branch", "--show-current"]).trim(),
            "feature"
        );
        assert_eq!(
            git(&remote_repo, &["config", "--get", "branch.feature.merge"])
                .trim(),
            "refs/heads/feature"
        );

        // A local branch already tracking the remote ref checks out that local branch.
        git(&remote_repo, &["checkout", "-q", "main"]);
        handle(
            "git.checkout",
            &json!({"cwd": remote_cwd, "branch": "origin/feature"}),
        )
        .unwrap();
        assert_eq!(
            git(&remote_repo, &["branch", "--show-current"]).trim(),
            "feature"
        );

        // Without tracking, an existing local target makes --track conflict, so
        // upstream falls back to checking out the remote ref (detached HEAD).
        git(&remote_repo, &["branch", "--unset-upstream"]);
        git(&remote_repo, &["checkout", "-q", "main"]);
        handle(
            "git.checkout",
            &json!({"cwd": remote_cwd, "branch": "origin/feature"}),
        )
        .unwrap();
        assert_eq!(git(&remote_repo, &["branch", "--show-current"]).trim(), "");
        assert_eq!(
            git(&remote_repo, &["rev-parse", "HEAD"]).trim(),
            feature_sha
        );

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&remote_repo);
        let _ = std::fs::remove_dir_all(&remote);
    }

    #[test]
    fn checkout_handler_reports_dirty_worktree_conflicts() {
        let repo = init_repo("checkout-dirty");
        let cwd = repo.to_str().unwrap();
        git(&repo, &["branch", "other"]);
        git(&repo, &["checkout", "-q", "other"]);
        std::fs::write(repo.join("a.txt"), "other content\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "other change"]);
        git(&repo, &["checkout", "-q", "main"]);
        std::fs::write(repo.join("a.txt"), "conflicting local\n").unwrap();

        let error =
            handle("git.checkout", &json!({"cwd": cwd, "branch": "other"})).unwrap_err();
        assert_eq!(
            error.0,
            "Uncommitted changes block checkout to other:\n  - a.txt"
        );
        assert_eq!(git(&repo, &["branch", "--show-current"]).trim(), "main");

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn checkout_handler_reports_untracked_overwrite_conflicts() {
        let repo = init_repo("checkout-untracked");
        let cwd = repo.to_str().unwrap();
        git(&repo, &["branch", "other"]);
        git(&repo, &["checkout", "-q", "other"]);
        std::fs::write(repo.join("b.txt"), "tracked on other\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "other untracked file"]);
        git(&repo, &["checkout", "-q", "main"]);
        std::fs::write(repo.join("b.txt"), "local untracked\n").unwrap();

        let error =
            handle("git.checkout", &json!({"cwd": cwd, "branch": "other"})).unwrap_err();
        assert_eq!(
            error.0,
            "Uncommitted changes block checkout to other:\n  - b.txt"
        );
        assert_eq!(git(&repo, &["branch", "--show-current"]).trim(), "main");

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn stash_and_checkout_restores_changes_and_drops_only_its_stash() {
        let repo = init_repo("stash-checkout");
        let cwd = repo.to_str().unwrap();
        git(&repo, &["branch", "feature"]);
        git(&repo, &["checkout", "-q", "feature"]);
        std::fs::write(repo.join("feature.txt"), "feature\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "feature"]);
        git(&repo, &["checkout", "-q", "main"]);
        std::fs::write(repo.join("kept.txt"), "existing stash\n").unwrap();
        git(&repo, &["stash", "push", "-q", "-u", "-m", "pre-existing stash"]);
        std::fs::write(repo.join("a.txt"), "changed\n").unwrap();
        std::fs::write(repo.join("untracked.txt"), "u\n").unwrap();

        let result = handle(
            "git.stashAndCheckout",
            &json!({"cwd": cwd, "branch": "feature"}),
        )
        .unwrap();
        assert!(result.is_none());
        assert_eq!(git(&repo, &["branch", "--show-current"]).trim(), "feature");
        assert_eq!(
            std::fs::read_to_string(repo.join("a.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "changed\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("untracked.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "u\n"
        );
        let stash_list = git(&repo, &["stash", "list"]);
        assert!(stash_list.contains("pre-existing stash"), "{stash_list}");
        assert!(
            !stash_list.contains("synara: stash before switching to feature"),
            "{stash_list}"
        );
        assert_eq!(stash_list.lines().count(), 1, "{stash_list}");

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn stash_and_checkout_restores_and_drops_stash_after_checkout_failure() {
        let repo = init_repo("stash-checkout-fail");
        let cwd = repo.to_str().unwrap();
        std::fs::write(repo.join("a.txt"), "local change\n").unwrap();
        std::fs::write(repo.join("untracked.txt"), "u\n").unwrap();

        let error = handle(
            "git.stashAndCheckout",
            &json!({"cwd": cwd, "branch": "missing-branch"}),
        )
        .unwrap_err();
        assert!(
            error
                .0
                .starts_with("Git command failed in GitCore.checkoutBranch.checkout: "),
            "{}",
            error.0
        );
        assert!(error.0.contains("missing-branch"), "{}", error.0);
        assert_eq!(git(&repo, &["branch", "--show-current"]).trim(), "main");
        assert_eq!(
            std::fs::read_to_string(repo.join("a.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "local change\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("untracked.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "u\n"
        );
        assert!(git(&repo, &["stash", "list"]).trim().is_empty());

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn stash_and_checkout_conflicted_reapply_resets_tree_and_keeps_stash() {
        let repo = init_repo("stash-conflict");
        let cwd = repo.to_str().unwrap();
        git(&repo, &["branch", "conflicting"]);
        git(&repo, &["checkout", "-q", "conflicting"]);
        std::fs::write(repo.join("a.txt"), "conflicting content\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "conflicting change"]);
        git(&repo, &["checkout", "-q", "main"]);
        std::fs::write(repo.join("a.txt"), "local edits that will conflict\n").unwrap();

        let error = handle(
            "git.stashAndCheckout",
            &json!({"cwd": cwd, "branch": "conflicting"}),
        )
        .unwrap_err();
        assert!(
            error
                .0
                .starts_with("Git command failed in GitCore.stashAndCheckout.stashApply: git stash apply "),
            "{}",
            error.0
        );
        assert!(
            error.0.contains(&format!(
                "({cwd}) - Stash could not be applied. Your changes are still saved in the stash."
            )),
            "{}",
            error.0
        );
        assert_eq!(
            git(&repo, &["branch", "--show-current"]).trim(),
            "conflicting"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("a.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "conflicting content\n"
        );
        assert_eq!(git(&repo, &["status", "--short"]).trim(), "");
        let stash_list = git(&repo, &["stash", "list"]);
        assert!(
            stash_list.contains("synara: stash before switching to conflicting"),
            "{stash_list}"
        );
        assert_eq!(stash_list.lines().count(), 1, "{stash_list}");

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn stash_info_reports_top_stash_including_untracked_files() {
        let repo = init_repo("stash-info");
        let cwd = repo.to_str().unwrap();
        std::fs::write(repo.join("a.txt"), "stashed changes\n").unwrap();
        std::fs::write(repo.join("new-file.txt"), "new file\n").unwrap();
        git(&repo, &["stash", "push", "-q", "-u", "-m", "test stash"]);

        let info = handle("git.stashInfo", &json!({"cwd": cwd}))
            .unwrap()
            .unwrap();
        assert_eq!(info["cwd"], cwd);
        assert_eq!(info["branch"], "main");
        assert_eq!(info["stashRef"], "stash@{0}");
        assert!(
            info["message"].as_str().unwrap().contains("test stash"),
            "{info}"
        );
        let files: Vec<&str> = info["files"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(files.contains(&"a.txt"), "{files:?}");
        assert!(files.contains(&"new-file.txt"), "{files:?}");

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn stash_info_without_stash_reports_missing_stash_error() {
        let repo = init_repo("stash-info-empty");
        let cwd = repo.to_str().unwrap();

        let error = handle("git.stashInfo", &json!({"cwd": cwd})).unwrap_err();
        assert!(
            error.0.starts_with(
                "Git command failed in GitCore.stashInfo: git stash list -n 1 --format=%gd%x09%gs ("
            ),
            "{}",
            error.0
        );
        assert!(error.0.contains(cwd), "{}", error.0);
        assert!(
            error.0.ends_with("No stash entry is available."),
            "{}",
            error.0
        );

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn stash_drop_uses_mutation_permit_and_git_errors() {
        let repo = init_repo("stash-drop");
        let cwd = repo.to_str().unwrap();
        std::fs::write(repo.join("a.txt"), "changed\n").unwrap();
        git(&repo, &["stash", "push", "-q", "-m", "keep"]);
        assert_eq!(git(&repo, &["stash", "list"]).lines().count(), 1);

        let missing = handle("git.stashDrop", &json!({"cwd": cwd, "stashRef": "  "}))
            .unwrap_err();
        assert_eq!(missing.0, "`stashRef` is required");

        let invalid = handle(
            "git.stashDrop",
            &json!({"cwd": cwd, "stashRef": "refs/stash"}),
        )
        .unwrap_err();
        assert!(
            invalid
                .0
                .starts_with("Git command failed in GitCore.stashDrop: git stash drop refs/stash ("),
            "{}",
            invalid.0
        );
        assert_eq!(git(&repo, &["stash", "list"]).lines().count(), 1);

        let key = resolve_repository_mutation_key(cwd);
        let permit = acquire_repository_mutation(cwd).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let thread_cwd = cwd.to_string();
        let dropper = std::thread::spawn(move || {
            let result = handle(
                "git.stashDrop",
                &json!({"cwd": thread_cwd, "stashRef": "stash@{0}"}),
            );
            tx.send(result.is_ok()).unwrap();
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while repository_mutation_count_for_test(&key) != Some(2) {
            assert!(
                std::time::Instant::now() < deadline,
                "stashDrop never queued behind the held permit"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            rx.try_recv().is_err(),
            "stashDrop bypassed the held mutation permit"
        );
        drop(permit);
        assert!(rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap());
        dropper.join().unwrap();
        assert_eq!(repository_mutation_count_for_test(&key), None);
        assert!(git(&repo, &["stash", "list"]).trim().is_empty());

        let error = handle(
            "git.stashDrop",
            &json!({"cwd": cwd, "stashRef": "stash@{0}"}),
        )
        .unwrap_err();
        assert!(
            error
                .0
                .starts_with("Git command failed in GitCore.stashDrop: git stash drop stash@{0} ("),
            "{}",
            error.0
        );
        assert!(error.0.contains(cwd), "{}", error.0);

        let _ = std::fs::remove_dir_all(&repo);
    }
}

#[cfg(test)]
mod remove_index_lock_tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn temp_path(tag: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "synara-ril-{tag}-{}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    fn init_repo(tag: &str) -> PathBuf {
        let dir = temp_path(tag);
        git(&dir, &["init", "-q", "-b", "main"]);
        git(&dir, &["config", "user.name", "Remove Index Lock Test"]);
        git(&dir, &["config", "user.email", "ril@example.test"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "seed"]);
        dir
    }

    fn git_path_lock(dir: &Path) -> PathBuf {
        let raw = git(dir, &["rev-parse", "--git-path", "index.lock"]);
        let raw = raw.trim();
        if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            dir.join(raw)
        }
    }

    #[test]
    fn resolve_index_lock_path_rejects_invalid_basenames() {
        let cwd = "C:\\repo";
        let expected = crate::git_pr::git_command_error(
            "GitCore.removeIndexLock",
            cwd,
            &["rev-parse", "--git-path", "index.lock"],
            "Git did not return a valid index lock path.",
        );
        for raw in ["", "   ", ".git/other.lock", ".git/index.lock.bak", ".git"] {
            let error = resolve_index_lock_path(cwd, raw).unwrap_err();
            assert_eq!(error.0, expected.0, "raw={raw:?}");
        }
    }

    #[test]
    fn resolve_index_lock_path_resolves_relative_and_keeps_absolute() {
        assert_eq!(
            resolve_index_lock_path("C:\\repo", ".git/index.lock").unwrap(),
            Path::new("C:\\repo").join(".git/index.lock")
        );
        let absolute = std::env::temp_dir().join("other-repo").join("index.lock");
        let raw = absolute.to_string_lossy().to_string();
        assert_eq!(resolve_index_lock_path("C:\\repo", &raw).unwrap(), absolute);
    }

    #[test]
    fn remove_index_lock_removes_repository_lock() {
        let repo = init_repo("remove");
        let cwd = repo.to_str().unwrap();
        let lock_path = repo.join(".git").join("index.lock");
        std::fs::write(&lock_path, "").unwrap();
        assert!(lock_path.exists());

        let result = handle("git.removeIndexLock", &json!({"cwd": cwd})).unwrap();
        assert!(result.is_none());
        assert!(!lock_path.exists());

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn remove_index_lock_surfaces_missing_lock_error() {
        let repo = init_repo("missing");
        let cwd = repo.to_str().unwrap();
        let lock_path = git_path_lock(&repo);
        assert!(!lock_path.exists());

        let error = handle("git.removeIndexLock", &json!({"cwd": cwd})).unwrap_err();
        let expected_prefix = format!(
            "Git command failed in GitCore.removeIndexLock: git rm {} ({cwd}) - ",
            lock_path.to_string_lossy()
        );
        assert!(error.0.starts_with(&expected_prefix), "{}", error.0);

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn remove_index_lock_reports_relative_path_resolution_failure() {
        let dir = temp_path("no-repo");
        // A missing cwd makes `git -C` fail deterministically, independent of
        // whether the OS temp directory happens to sit inside a repository.
        let cwd = dir.join("absent").to_string_lossy().to_string();

        let error = handle("git.removeIndexLock", &json!({"cwd": cwd})).unwrap_err();
        assert!(
            error.0.starts_with(
                "Git command failed in GitCore.removeIndexLock.resolvePath: git rev-parse --git-path index.lock ("
            ),
            "{}",
            error.0
        );
        assert!(error.0.contains(&cwd), "{}", error.0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_index_lock_follows_linked_worktree_gitfile_indirection() {
        let repo = init_repo("worktree");
        let worktree = repo.with_file_name(format!(
            "{}-wt",
            repo.file_name().unwrap().to_string_lossy()
        ));
        let _ = std::fs::remove_dir_all(&worktree);
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "linked",
                worktree.to_str().unwrap(),
            ],
        );

        let main_lock = repo.join(".git").join("index.lock");
        let worktree_lock = git_path_lock(&worktree);
        // The linked worktree's lock resolves through its gitfile into the
        // shared common dir, not the main worktree's `.git/index.lock`.
        assert_ne!(worktree_lock, main_lock);
        std::fs::write(&main_lock, "").unwrap();
        std::fs::write(&worktree_lock, "").unwrap();

        let result = handle(
            "git.removeIndexLock",
            &json!({"cwd": worktree.to_str().unwrap()}),
        )
        .unwrap();
        assert!(result.is_none());
        assert!(!worktree_lock.exists());
        assert!(main_lock.exists());

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&worktree);
    }
}

#[cfg(test)]
mod create_detached_worktree_tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn temp_path(tag: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "synara-cdw-{tag}-{}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    fn init_repo(tag: &str) -> PathBuf {
        let dir = temp_path(tag);
        git(&dir, &["init", "-q", "-b", "main"]);
        git(&dir, &["config", "user.name", "Create Detached Worktree Test"]);
        git(&dir, &["config", "user.email", "cdw@example.test"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "seed"]);
        dir
    }

    fn remove_worktree(repo: &Path, worktree: &Path) {
        let _ = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["worktree", "remove", "--force"])
            .arg(worktree)
            .output();
        let _ = std::fs::remove_dir_all(worktree);
    }

    #[test]
    fn worktree_base_refresh_only_advances_a_behind_checkout() {
        let origin = init_repo("base");
        let parent = temp_path("base-local");
        git(&parent, &["clone", "-q", origin.to_str().unwrap(), "copy"]);
        let repo = parent.join("copy");
        let local = git(&repo, &["rev-parse", "HEAD"]);
        git(&origin, &["commit", "--allow-empty", "-m", "updated base"]);
        let remote = git(&origin, &["rev-parse", "HEAD"]);
        let create = |fetch: bool, copy: bool| {
            let path = parent.join("checkout");
            let mut payload = json!({"cwd":repo, "ref":"HEAD", "path":path, "startFromUpstream":fetch});
            if copy {
                payload["copyChangesFrom"] = json!(repo);
            }
            handle("git.createDetachedWorktree", &payload).unwrap();
            let head = git(&path, &["rev-parse", "HEAD"]);
            remove_worktree(&repo, &path);
            head
        };
        assert_eq!(create(false, false), local);
        assert_eq!(create(true, false), remote);
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]), local);
        std::fs::write(repo.join("a.txt"), "changed").unwrap();
        assert_eq!(create(true, true), local);
        git(&repo, &["-c", "user.name=Test", "-c", "user.email=test@example.test", "commit", "-am", "diverged"]);
        assert_eq!(create(true, false), git(&repo, &["rev-parse", "HEAD"]));
        let _ = std::fs::remove_dir_all(parent);
        let _ = std::fs::remove_dir_all(origin);
    }

    #[test]
    fn create_detached_worktree_checks_out_commit_without_branch() {
        let repo = init_repo("detached");
        let parent = temp_path("detached-parent");
        let wt = parent.join("wt");
        let cwd = repo.to_str().unwrap();
        let head = git(&repo, &["rev-parse", "HEAD"]).trim().to_string();

        let result = handle(
            "git.createDetachedWorktree",
            &json!({
                "cwd": cwd,
                "ref": "HEAD",
                "path": wt.to_string_lossy(),
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(result["worktree"]["path"], wt.to_string_lossy().as_ref());
        assert_eq!(result["worktree"]["ref"], head);
        assert_eq!(result["worktree"]["branch"], Value::Null);
        assert_eq!(git(&wt, &["rev-parse", "HEAD"]).trim(), head);
        assert_eq!(git(&wt, &["branch", "--show-current"]).trim(), "");
        assert_eq!(
            std::fs::read_to_string(wt.join("a.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "one\n"
        );

        remove_worktree(&repo, &wt);
        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn create_detached_worktree_validates_input_and_maps_ref_errors() {
        let repo = init_repo("invalid-ref");
        let parent = temp_path("invalid-ref-parent");
        let wt = parent.join("wt");
        let cwd = repo.to_str().unwrap();

        let missing_ref = handle(
            "git.createDetachedWorktree",
            &json!({"cwd": cwd, "path": wt.to_string_lossy()}),
        )
        .unwrap_err();
        assert_eq!(missing_ref.0, "`ref` is required");

        let blank_path = handle(
            "git.createDetachedWorktree",
            &json!({"cwd": cwd, "ref": "HEAD", "path": "   "}),
        )
        .unwrap_err();
        assert_eq!(blank_path.0, "`path` must be a non-empty string");

        let error = handle(
            "git.createDetachedWorktree",
            &json!({
                "cwd": cwd,
                "ref": "refs/heads/missing",
                "path": wt.to_string_lossy(),
                "newBranch": "synara/notstarted",
            }),
        )
        .unwrap_err();
        let expected_prefix = format!(
            "Git command failed in GitCore.createDetachedWorktree.resolveRef: git rev-parse --verify --end-of-options refs/heads/missing^{{commit}} ({cwd}) - "
        );
        assert!(error.0.starts_with(&expected_prefix), "{}", error.0);
        assert!(error.0.contains("failed:"), "{}", error.0);
        assert!(!wt.exists());
        assert!(git(&repo, &["branch", "--list", "synara/notstarted"])
            .trim()
            .is_empty());

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn create_detached_worktree_maps_copy_source_mismatch_and_existing_path() {
        let repo = init_repo("mismatch");
        let parent = temp_path("mismatch-parent");
        let wt = parent.join("wt");
        let cwd = repo.to_str().unwrap();
        let first = git(&repo, &["rev-parse", "HEAD"]).trim().to_string();
        std::fs::write(repo.join("a.txt"), "two\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "second"]);
        let head = git(&repo, &["rev-parse", "HEAD"]).trim().to_string();

        let error = handle(
            "git.createDetachedWorktree",
            &json!({
                "cwd": cwd,
                "ref": first,
                "path": wt.to_string_lossy(),
                "copyChangesFrom": cwd,
            }),
        )
        .unwrap_err();
        let expected = crate::git_pr::git_command_error(
            "GitCore.createDetachedWorktree",
            cwd,
            &["worktree", "add", "--detach", "<path>", first.as_str()],
            "Cannot copy checkout changes because the selected ref is not that checkout's HEAD.",
        );
        assert_eq!(error.0, expected.0);
        assert!(!wt.exists());

        let blocked = parent.join("blocked");
        std::fs::write(&blocked, "occupied\n").unwrap();
        let error = handle(
            "git.createDetachedWorktree",
            &json!({
                "cwd": cwd,
                "ref": "HEAD",
                "path": blocked.to_string_lossy(),
            }),
        )
        .unwrap_err();
        assert!(
            error.0.starts_with(&format!(
                "Git command failed in GitCore.createDetachedWorktree: git -c checkout.workers=0 worktree add --detach {} {} ({cwd}) - ",
                blocked.to_string_lossy(),
                head
            )),
            "{}",
            error.0
        );

        git(&repo, &["config", "checkout.workers", "2"]);
        let error = handle(
            "git.createDetachedWorktree",
            &json!({
                "cwd": cwd,
                "ref": "HEAD",
                "path": blocked.to_string_lossy(),
            }),
        )
        .unwrap_err();
        assert!(
            error.0.starts_with(&format!(
                "Git command failed in GitCore.createDetachedWorktree: git worktree add --detach {} {} ({cwd}) - ",
                blocked.to_string_lossy(),
                head
            )),
            "{}",
            error.0
        );

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn create_detached_worktree_branch_backed_and_rolls_back_on_add_failure() {
        let repo = init_repo("branch");
        let parent = temp_path("branch-parent");
        let wt = parent.join("wt");
        let cwd = repo.to_str().unwrap();
        let head = git(&repo, &["rev-parse", "HEAD"]).trim().to_string();

        let result = handle(
            "git.createDetachedWorktree",
            &json!({
                "cwd": cwd,
                "ref": "HEAD",
                "path": wt.to_string_lossy(),
                "newBranch": "synara/feature",
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(result["worktree"]["ref"], head);
        assert_eq!(result["worktree"]["branch"], "synara/feature");
        assert_eq!(git(&wt, &["symbolic-ref", "--short", "HEAD"]).trim(), "synara/feature");
        assert_eq!(
            git(&repo, &["rev-parse", "refs/heads/synara/feature"]).trim(),
            head
        );
        remove_worktree(&repo, &wt);

        let blocked = parent.join("blocked");
        std::fs::write(&blocked, "occupied\n").unwrap();
        let error = handle(
            "git.createDetachedWorktree",
            &json!({
                "cwd": cwd,
                "ref": "HEAD",
                "path": blocked.to_string_lossy(),
                "newBranch": "synara/rollback",
            }),
        )
        .unwrap_err();
        assert!(
            error
                .0
                .starts_with("Git command failed in GitCore.createDetachedWorktree: git "),
            "{}",
            error.0
        );
        assert!(git(&repo, &["branch", "--list", "synara/rollback"])
            .trim()
            .is_empty());

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn create_detached_worktree_copies_changes_and_reports_phases() {
        let repo = init_repo("copy");
        let parent = temp_path("copy-parent");
        let wt = parent.join("wt");
        std::fs::write(repo.join(".gitignore"), ".env\n").unwrap();
        std::fs::write(repo.join(".worktreeinclude"), ".env\n").unwrap();
        git(&repo, &["add", ".gitignore", ".worktreeinclude"]);
        git(&repo, &["commit", "-q", "-m", "configure worktree files"]);
        std::fs::write(repo.join("a.txt"), "locally edited\n").unwrap();
        std::fs::write(repo.join("notes.txt"), "untracked note\n").unwrap();
        std::fs::write(repo.join(".env"), "LOCAL_ONLY=yes\n").unwrap();
        let cwd = repo.to_str().unwrap();
        let head = git(&repo, &["rev-parse", "HEAD"]).trim().to_string();

        let mut events = Vec::new();
        let result = create_detached_worktree_streaming(
            cwd,
            &json!({
                "ref": "HEAD",
                "path": wt.to_string_lossy(),
                "newBranch": "synara/copy",
                "copyChangesFrom": cwd,
                "progressId": "progress-1",
            }),
            &mut |event| events.push(event),
        )
        .unwrap();
        assert_eq!(result["worktree"]["ref"], head);
        assert_eq!(result["worktree"]["branch"], "synara/copy");
        let phases: Vec<&str> = events
            .iter()
            .filter(|event| event["kind"] == "phase_started")
            .filter_map(|event| event["phase"].as_str())
            .collect();
        assert_eq!(phases, vec!["branch", "worktree", "copy-changes"]);
        assert!(events
            .iter()
            .all(|event| event["progressId"] == "progress-1"));
        assert_eq!(events.last().unwrap()["kind"], "completed");
        assert_eq!(
            std::fs::read_to_string(wt.join("a.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "locally edited\n"
        );
        assert_eq!(
            std::fs::read_to_string(wt.join("notes.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "untracked note\n"
        );
        assert_eq!(
            std::fs::read_to_string(wt.join(".env"))
                .unwrap()
                .replace("\r\n", "\n"),
            "LOCAL_ONLY=yes\n"
        );

        remove_worktree(&repo, &wt);
        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn create_detached_worktree_waits_for_repository_mutation_permit() {
        let repo = init_repo("mutation");
        let parent = temp_path("mutation-parent");
        let wt = parent.join("wt");
        let cwd = repo.to_str().unwrap().to_string();
        let key = resolve_repository_mutation_key(&cwd);
        let permit = acquire_repository_mutation(&cwd).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let thread_cwd = cwd.clone();
        let thread_wt = wt.to_string_lossy().to_string();
        let worker = std::thread::spawn(move || {
            let result = handle(
                "git.createDetachedWorktree",
                &json!({
                    "cwd": thread_cwd,
                    "ref": "HEAD",
                    "path": thread_wt,
                }),
            );
            tx.send(result.map(|value| value.is_some())).unwrap();
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while repository_mutation_count_for_test(&key) != Some(2) {
            assert!(
                std::time::Instant::now() < deadline,
                "createDetachedWorktree never queued behind the held permit"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            rx.try_recv().is_err(),
            "createDetachedWorktree bypassed the held mutation permit"
        );
        drop(permit);
        assert!(rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap());
        worker.join().unwrap();
        assert_eq!(repository_mutation_count_for_test(&key), None);
        assert!(wt.join("a.txt").is_file());

        remove_worktree(&repo, &wt);
        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&parent);
    }
}

#[cfg(test)]
mod remove_worktree_tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn temp_path(tag: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "synara-rwt-{tag}-{}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    fn init_repo(tag: &str) -> PathBuf {
        let dir = temp_path(tag);
        git(&dir, &["init", "-q", "-b", "main"]);
        git(&dir, &["config", "user.name", "Remove Worktree Test"]);
        git(&dir, &["config", "user.email", "rwt@example.test"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "seed"]);
        dir
    }

    fn add_worktree(repo: &Path, wt: &Path, branch: &str) {
        if let Some(parent) = wt.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        git(
            repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                branch,
                wt.to_str().unwrap(),
                "HEAD",
            ],
        );
    }

    fn add_detached_worktree(repo: &Path, wt: &Path) {
        if let Some(parent) = wt.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        git(
            repo,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                wt.to_str().unwrap(),
                "HEAD",
            ],
        );
    }

    #[test]
    fn remove_worktree_validates_input() {
        let repo = init_repo("validate");
        let cwd = repo.to_str().unwrap();
        let parent = temp_path("validate-wt");
        let wt = parent.join("wt");
        let wt_string = wt.to_string_lossy().to_string();

        assert_eq!(
            handle("git.removeWorktree", &json!({"cwd": cwd})).unwrap_err().0,
            "`path` is required"
        );
        assert_eq!(
            handle("git.removeWorktree", &json!({"cwd": cwd, "path": "   "}))
                .unwrap_err()
                .0,
            "`path` is required"
        );
        assert_eq!(
            handle(
                "git.removeWorktree",
                &json!({"cwd": cwd, "path": wt_string, "force": "yes"}),
            )
            .unwrap_err()
            .0,
            "`force` must be a boolean"
        );
        assert_eq!(
            handle(
                "git.removeWorktree",
                &json!({"cwd": cwd, "path": wt_string, "reclaimTemporaryBranch": 1}),
            )
            .unwrap_err()
            .0,
            "`reclaimTemporaryBranch` must be a boolean"
        );
        assert_eq!(
            handle(
                "git.removeWorktree",
                &json!({"cwd": cwd, "path": wt_string, "archiveCleanup": true}),
            )
            .unwrap_err()
            .0,
            "`archiveCleanup` must be an object"
        );
        assert_eq!(
            handle(
                "git.removeWorktree",
                &json!({
                    "cwd": cwd,
                    "path": wt_string,
                    "archiveCleanup": {"archiveSequence": 1},
                }),
            )
            .unwrap_err()
            .0,
            "`archiveCleanup.threadId` must be a non-empty string"
        );
        assert_eq!(
            handle(
                "git.removeWorktree",
                &json!({
                    "cwd": cwd,
                    "path": wt_string,
                    "archiveCleanup": {"threadId": "t1", "archiveSequence": -1},
                }),
            )
            .unwrap_err()
            .0,
            "`archiveCleanup.archiveSequence` must be a non-negative integer"
        );

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn remove_worktree_reports_dirty_locked_missing_and_registered_cases() {
        let repo = init_repo("lifecycle");
        let cwd = repo.to_str().unwrap();
        let parent = temp_path("lifecycle-wt");

        let dirty = parent.join("dirty");
        add_worktree(&repo, &dirty, "topic-dirty");
        std::fs::write(dirty.join("a.txt"), "dirty\n").unwrap();
        let dirty_string = dirty.to_string_lossy().to_string();
        let error = handle(
            "git.removeWorktree",
            &json!({"cwd": cwd, "path": dirty_string}),
        )
        .unwrap_err();
        let prefix = format!(
            "Git command failed in GitCore.removeWorktree: git worktree remove {dirty_string} ({cwd}) - git worktree remove {dirty_string} failed (cwd: {cwd}): Git command failed in GitCore.removeWorktree: git worktree remove {dirty_string} ({cwd}) - "
        );
        assert!(error.0.starts_with(&prefix), "{}", error.0);
        assert!(
            error.0.contains("contains modified or untracked files"),
            "{}",
            error.0
        );
        assert!(dirty.exists());
        assert!(handle(
            "git.removeWorktree",
            &json!({"cwd": cwd, "path": dirty_string, "force": true}),
        )
        .unwrap()
        .is_none());
        assert!(!dirty.exists());

        let locked = parent.join("locked");
        add_worktree(&repo, &locked, "topic-locked");
        let locked_string = locked.to_string_lossy().to_string();
        git(&repo, &["worktree", "lock", &locked_string]);
        let error = handle(
            "git.removeWorktree",
            &json!({"cwd": cwd, "path": locked_string, "force": true}),
        )
        .unwrap_err();
        assert!(
            error.0.contains("cannot remove a locked working tree"),
            "{}",
            error.0
        );
        assert!(locked.exists());
        git(&repo, &["worktree", "unlock", &locked_string]);
        assert!(handle(
            "git.removeWorktree",
            &json!({"cwd": cwd, "path": locked_string, "force": true}),
        )
        .unwrap()
        .is_none());
        assert!(!locked.exists());

        let unregistered = parent.join("not-registered");
        let error = handle(
            "git.removeWorktree",
            &json!({
                "cwd": cwd,
                "path": unregistered.to_string_lossy(),
                "force": true,
            }),
        )
        .unwrap_err();
        assert!(error.0.contains("is not a working tree"), "{}", error.0);

        let vanished = parent.join("vanished");
        add_worktree(&repo, &vanished, "topic-vanished");
        std::fs::remove_dir_all(&vanished).unwrap();
        let final_wt = parent.join("final");
        add_worktree(&repo, &final_wt, "topic-final");
        assert!(handle(
            "git.removeWorktree",
            &json!({"cwd": cwd, "path": final_wt.to_string_lossy()}),
        )
        .unwrap()
        .is_none());
        assert!(!final_wt.exists());
        let listed = git(&repo, &["worktree", "list", "--porcelain"]);
        assert_eq!(
            listed.lines().filter(|line| line.starts_with("worktree ")).count(),
            1,
            "stale worktree metadata was not pruned: {listed}"
        );

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn remove_worktree_reclaims_only_exact_temporary_branches() {
        assert!(is_temporary_worktree_branch("synara/deadbeef"));
        assert!(is_temporary_worktree_branch("  SYNARA/DEADBEEF  "));
        assert!(is_temporary_worktree_branch("dpcode/0123abcd"));
        assert!(is_temporary_worktree_branch("t3code/deadbeef"));
        assert!(!is_temporary_worktree_branch("synara/feature"));
        assert!(!is_temporary_worktree_branch("synara/feature/demo"));
        assert!(!is_temporary_worktree_branch("synara/semantic-branch"));
        assert!(!is_temporary_worktree_branch("feature/deadbeef"));
        assert!(!is_temporary_worktree_branch("dpcode/semantic-branch"));
        assert!(!is_temporary_worktree_branch("synara/deadbee"));
        assert!(!is_temporary_worktree_branch("main"));

        let repo = init_repo("reclaim");
        let cwd = repo.to_str().unwrap();
        let parent = temp_path("reclaim-wt");
        for (index, (branch, should_reclaim)) in [
            ("synara/deadbeef", true),
            ("synara/feature", false),
            ("feature/deadbeef", false),
            ("t3code/0123abcd", true),
        ]
        .into_iter()
        .enumerate()
        {
            let wt = parent.join(format!("wt-{index}"));
            add_worktree(&repo, &wt, branch);
            assert!(handle(
                "git.removeWorktree",
                &json!({
                    "cwd": cwd,
                    "path": wt.to_string_lossy(),
                    "force": true,
                    "reclaimTemporaryBranch": true,
                }),
            )
            .unwrap()
            .is_none());
            assert!(!wt.exists());
            let remaining = git(&repo, &["branch", "--list", branch]);
            assert_eq!(
                remaining.trim().is_empty(),
                should_reclaim,
                "branch {branch} reclamation mismatch: {remaining}"
            );
        }

        let detached = parent.join("wt-detached");
        add_detached_worktree(&repo, &detached);
        assert!(handle(
            "git.removeWorktree",
            &json!({
                "cwd": cwd,
                "path": detached.to_string_lossy(),
                "force": true,
                "reclaimTemporaryBranch": true,
            }),
        )
        .unwrap()
        .is_none());
        assert!(!detached.exists());

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn remove_worktree_waits_for_repository_mutation_permit() {
        let repo = init_repo("mutation");
        let cwd = repo.to_str().unwrap().to_string();
        let parent = temp_path("mutation-wt");
        let wt = parent.join("wt");
        add_worktree(&repo, &wt, "topic-mutation");
        let key = resolve_repository_mutation_key(&cwd);
        let permit = acquire_repository_mutation(&cwd).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let thread_cwd = cwd.clone();
        let thread_wt = wt.to_string_lossy().to_string();
        let worker = std::thread::spawn(move || {
            let result = handle(
                "git.removeWorktree",
                &json!({
                    "cwd": thread_cwd,
                    "path": thread_wt,
                    "force": true,
                }),
            );
            tx.send(result.map(|value| value.is_some())).unwrap();
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while repository_mutation_count_for_test(&key) != Some(2) {
            assert!(
                std::time::Instant::now() < deadline,
                "removeWorktree never queued behind the held permit"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            rx.try_recv().is_err(),
            "removeWorktree bypassed the held mutation permit"
        );
        drop(permit);
        assert!(!rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap());
        worker.join().unwrap();
        assert_eq!(repository_mutation_count_for_test(&key), None);
        assert!(!wt.exists());

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn archive_cleanup_validation_checks_event_session_location_branch_and_owners() {
        let root = temp_path("archive");
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Archive Test"]);
        git(&repo, &["config", "user.email", "archive@example.test"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "seed"]);

        let worktrees = root.join("worktrees");
        std::fs::create_dir_all(&worktrees).unwrap();
        let wt = worktrees.join("wt");
        add_worktree(&repo, &wt, "topic");
        let wt_string = wt.to_string_lossy().to_string();
        let worktrees_string = worktrees.to_string_lossy().to_string();
        let archived_at = "2026-01-01T00:00:00.000Z";

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE orchestration_events (
                aggregate_kind TEXT, stream_id TEXT, sequence INTEGER,
                event_type TEXT, payload_json TEXT
            );
            CREATE TABLE projection_threads (
                thread_id TEXT, worktree_path TEXT,
                associated_worktree_path TEXT, archived_at TEXT
            );
            CREATE TABLE projection_thread_sessions (
                thread_id TEXT PRIMARY KEY, status TEXT
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_events \
             (aggregate_kind, stream_id, sequence, event_type, payload_json) \
             VALUES ('thread', 't1', 7, 'thread.archived', ?1)",
            rusqlite::params![json!({"threadId": "t1", "archivedAt": archived_at}).to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_threads \
             (thread_id, worktree_path, associated_worktree_path, archived_at) \
             VALUES ('t1', ?1, NULL, ?2)",
            rusqlite::params![wt_string, archived_at],
        )
        .unwrap();

        fn validate(
            conn: &rusqlite::Connection,
            sequence: i64,
            path: &str,
            worktrees: &str,
        ) -> Result<(), WsErr> {
            validate_archive_worktree_removal(conn, "t1", sequence, path, worktrees)
        }

        assert!(validate(&conn, 7, &wt_string, &worktrees_string).is_ok());
        assert_eq!(
            validate(&conn, 8, &wt_string, &worktrees_string).unwrap_err().0,
            "Archive cleanup is no longer safe for this task."
        );

        conn.execute(
            "INSERT INTO projection_thread_sessions (thread_id, status) VALUES ('t1', 'running')",
            [],
        )
        .unwrap();
        assert_eq!(
            validate(&conn, 7, &wt_string, &worktrees_string).unwrap_err().0,
            "Archive cleanup is no longer safe for this task."
        );
        conn.execute(
            "UPDATE projection_thread_sessions SET status = 'stopped' WHERE thread_id = 't1'",
            [],
        )
        .unwrap();
        assert!(validate(&conn, 7, &wt_string, &worktrees_string).is_ok());

        conn.execute(
            "INSERT INTO projection_threads \
             (thread_id, worktree_path, associated_worktree_path, archived_at) \
             VALUES ('t2', ?1, NULL, ?2)",
            rusqlite::params![wt_string, archived_at],
        )
        .unwrap();
        assert_eq!(
            validate(&conn, 7, &wt_string, &worktrees_string).unwrap_err().0,
            "Another task still refers to this worktree."
        );
        conn.execute("DELETE FROM projection_threads WHERE thread_id = 't2'", [])
            .unwrap();

        let outside = root.join("outside");
        add_worktree(&repo, &outside, "outside-topic");
        assert_eq!(
            validate(
                &conn,
                7,
                &outside.to_string_lossy(),
                &worktrees_string,
            )
            .unwrap_err()
            .0,
            "Archive cleanup only removes managed worktrees."
        );

        let detached = worktrees.join("detached");
        add_detached_worktree(&repo, &detached);
        let detached_string = detached.to_string_lossy().to_string();
        conn.execute(
            "UPDATE projection_threads SET worktree_path = ?1 WHERE thread_id = 't1'",
            rusqlite::params![detached_string],
        )
        .unwrap();
        assert_eq!(
            validate(&conn, 7, &detached_string, &worktrees_string)
                .unwrap_err()
                .0,
            "Archive cleanup kept a worktree without a branch."
        );

        conn.execute(
            "UPDATE projection_threads SET worktree_path = ?1, archived_at = 'other' WHERE thread_id = 't1'",
            rusqlite::params![wt_string],
        )
        .unwrap();
        assert_eq!(
            validate(&conn, 7, &wt_string, &worktrees_string).unwrap_err().0,
            "Archive cleanup is no longer safe for this task."
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
